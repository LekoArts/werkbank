//! Posts one message to one Slack channel. Write-only by design: the only
//! endpoint is `chat.postMessage`, so the token needs nothing but `chat:write`.

use anyhow::{anyhow, bail, Result};
use serde_json::{json, Value};

use crate::core::runner::Runner;

const POST: &[&str] = &[
    "curl",
    "-sS",
    "--connect-timeout",
    "5",
    "--max-time",
    "15",
    "https://slack.com/api/chat.postMessage",
    "-H",
    "Content-Type: application/x-www-form-urlencoded",
    "-H",
    "@-",
];

/// Where to post and with which user token.
#[derive(Clone, PartialEq, Eq)]
pub struct Slack {
    pub token: String,
    pub channel: String,
}

impl std::fmt::Debug for Slack {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Slack")
            .field("channel", &self.channel)
            .finish_non_exhaustive()
    }
}

impl Slack {
    /// `SLACK_USER_TOKEN` and `SLACK_CHANNEL`, from the env or the plugin `.env`.
    pub fn load() -> Option<Slack> {
        Some(Slack {
            token: crate::core::env_or_dotenv("SLACK_USER_TOKEN")?,
            channel: crate::core::env_or_dotenv("SLACK_CHANNEL")?,
        })
    }

    /// Posts `text` to the channel, or into the thread of the message
    /// `thread_ts`, and returns the new message's `ts`. The token goes to curl
    /// as a header on stdin (`-H @-`), so it is never in argv, `ps`, or an
    /// error message. A `footer` is a small context line under the body.
    pub fn post_message<R: Runner>(
        &self,
        runner: &R,
        text: &str,
        footer: Option<&str>,
        thread_ts: Option<&str>,
    ) -> Result<String> {
        let header = format!("Authorization: Bearer {}\n", self.token);
        let argv = post_argv(&self.channel, text, footer, thread_ts);
        let argv: Vec<&str> = argv.iter().map(String::as_str).collect();
        let out = runner
            .run(&argv, Some(header.as_bytes()), None)
            // The runner's timeout error quotes argv, which holds the whole message.
            .map_err(|_| anyhow!("Slack: curl did not finish"))?;
        if !out.success() {
            bail!("Slack: curl exited {}: {}", out.status, out.stderr.trim());
        }
        parse_reply(&out.stdout)
    }
}

/// The argv `post_message` runs; no secret in it. The body is always a
/// `verbatim` section: Slack then leaves `@mastra/core` alone instead of
/// turning it into a mention of a `@mastra` group, and only our explicit
/// `<@U…>` and `<url>` markup links. `text` stays the plain fallback that
/// notifications show.
pub fn post_argv(
    channel: &str,
    text: &str,
    footer: Option<&str>,
    thread_ts: Option<&str>,
) -> Vec<String> {
    let mut blocks = vec![json!({
        "type": "section",
        "text": {"type": "mrkdwn", "text": link_urls(text), "verbatim": true},
    })];
    if let Some(footer) = footer {
        blocks.push(json!({
            "type": "context",
            "elements": [{"type": "mrkdwn", "text": footer, "verbatim": true}],
        }));
    }
    let mut fields = vec![
        format!("channel={channel}"),
        format!("text={text}"),
        format!("blocks={}", Value::Array(blocks)),
        "link_names=false".into(),
    ];
    if let Some(ts) = thread_ts {
        fields.push(format!("thread_ts={ts}"));
    }
    POST.iter()
        .map(|s| s.to_string())
        .chain(
            fields
                .into_iter()
                .flat_map(|f| ["--data-urlencode".into(), f]),
        )
        .collect()
}

/// Bare `http(s)://` URLs outside code wrapped as `<url>`, since a verbatim
/// section doesn't link them. A URL already inside `<…>` or after a `|` is
/// left alone, and so is trailing punctuation.
pub fn link_urls(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 16);
    let (mut fence, mut inline) = (false, false);
    let mut prev = ' ';
    let mut i = 0;
    while i < text.len() {
        let rest = &text[i..];
        if rest.starts_with("```") {
            fence = !fence;
            out.push_str("```");
            i += 3;
            prev = '`';
            continue;
        }
        let c = rest.chars().next().expect("i is a char boundary");
        if c == '`' && !fence {
            inline = !inline;
        }
        let url_start = rest.starts_with("https://") || rest.starts_with("http://");
        if url_start && !fence && !inline && prev != '<' && prev != '|' {
            let end = rest
                .find(|c: char| c.is_whitespace() || "<>|`".contains(c))
                .unwrap_or(rest.len());
            let mut url = &rest[..end];
            loop {
                let trimmed = url.trim_end_matches(['.', ',', ';', ':', '!', '?', '\'', '"']);
                let opens = trimmed.matches('(').count();
                let trimmed = match trimmed.strip_suffix(')') {
                    Some(t) if opens < trimmed.matches(')').count() => t,
                    _ => trimmed,
                };
                if trimmed.len() == url.len() {
                    break;
                }
                url = trimmed;
            }
            out.push('<');
            out.push_str(url);
            out.push('>');
            i += url.len();
            prev = '>';
            continue;
        }
        out.push(c);
        prev = c;
        i += c.len_utf8();
    }
    out
}

fn parse_reply(text: &str) -> Result<String> {
    let v: Value =
        serde_json::from_str(text).map_err(|e| anyhow!("Slack: invalid JSON reply: {e}"))?;
    if v["ok"].as_bool() == Some(true) {
        return Ok(v["ts"].as_str().unwrap_or_default().to_string());
    }
    bail!("Slack: {}", v["error"].as_str().unwrap_or("request failed"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::runner::{FakeRunner, Output};

    const OK: &str = include_str!("../../tests/fixtures/slack/ok.json");
    const ERR: &str = include_str!("../../tests/fixtures/slack/error.json");
    const TOKEN: &str = "xoxp-test-not-a-real-token";

    fn slack() -> Slack {
        Slack {
            token: TOKEN.into(),
            channel: "C0000000001".into(),
        }
    }

    fn argv(text: &str) -> Vec<String> {
        post_argv("C0000000001", text, None, None)
    }

    fn refs(v: &[String]) -> Vec<&str> {
        v.iter().map(String::as_str).collect()
    }

    #[test]
    fn posts_to_chat_post_message_with_the_token_only_on_stdin() {
        let f = FakeRunner::new();
        let a = argv("hi & bye");
        f.ok(&refs(&a), None, OK);
        slack().post_message(&f, "hi & bye", None, None).unwrap();
        let calls = f.calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(
            calls[0]
                .argv
                .iter()
                .filter(|a| a.contains("slack.com"))
                .collect::<Vec<_>>(),
            ["https://slack.com/api/chat.postMessage"]
        );
        assert!(calls[0].argv.contains(&"channel=C0000000001".to_string()));
        assert!(calls[0].argv.contains(&"text=hi & bye".to_string()));
        assert!(calls[0]
            .argv
            .iter()
            .all(|a| !a.contains(TOKEN) && !a.starts_with("token=")));
        assert_eq!(
            calls[0].stdin.as_deref(),
            Some(format!("Authorization: Bearer {TOKEN}\n").as_bytes())
        );
    }

    #[test]
    fn slack_errors_and_curl_failures_never_show_the_token() {
        let f = FakeRunner::new();
        let a = argv("x");
        f.ok(&refs(&a), None, ERR);
        let err = slack()
            .post_message(&f, "x", None, None)
            .unwrap_err()
            .to_string();
        assert_eq!(err, "Slack: not_in_channel");

        let f = FakeRunner::new();
        f.respond(
            &refs(&a),
            None,
            Output {
                status: 6,
                stdout: String::new(),
                stderr: "Could not resolve host: slack.com".into(),
            },
        );
        let err = slack()
            .post_message(&f, "x", None, None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("curl exited 6"), "{err}");
        assert!(!err.contains(TOKEN));

        let f = FakeRunner::new();
        f.fail(&refs(&a), None);
        let err = slack()
            .post_message(&f, "x", None, None)
            .unwrap_err()
            .to_string();
        assert_eq!(err, "Slack: curl did not finish");

        let f = FakeRunner::new();
        f.ok(&refs(&a), None, "<html>");
        assert!(slack().post_message(&f, "x", None, None).is_err());

        assert!(!format!("{:?}", slack()).contains(TOKEN));
    }

    fn blocks(a: &[String]) -> Value {
        let b = a.iter().find_map(|s| s.strip_prefix("blocks=")).unwrap();
        serde_json::from_str(b).unwrap()
    }

    #[test]
    fn the_body_is_a_verbatim_section_with_the_footer_under_it() {
        let a = post_argv("C1", "<@U1> hi \"there\"", Some("via werkbank"), None);
        assert!(a.contains(&"text=<@U1> hi \"there\"".to_string()), "{a:?}");
        assert!(a.contains(&"link_names=false".to_string()));
        let v = blocks(&a);
        assert_eq!(v[0]["type"], "section");
        assert_eq!(v[0]["text"]["text"], "<@U1> hi \"there\"");
        assert_eq!(v[0]["text"]["verbatim"], true, "no @group auto-mentions");
        assert_eq!(v[1]["type"], "context");
        assert_eq!(v[1]["elements"][0]["text"], "via werkbank");
        let bare = post_argv("C1", "x", None, None);
        assert_eq!(blocks(&bare).as_array().unwrap().len(), 1);
        assert!(!bare.iter().any(|s| s.starts_with("thread_ts=")));
    }

    #[test]
    fn a_reply_goes_into_the_thread_and_the_ts_comes_back() {
        let a = post_argv("C1", "x", None, Some("1794500000.000100"));
        assert!(a.contains(&"thread_ts=1794500000.000100".to_string()));
        let f = FakeRunner::new();
        f.ok(&refs(&argv("x")), None, OK);
        let ts = slack().post_message(&f, "x", None, None).unwrap();
        assert_eq!(ts, "1794500000.000100");
    }

    #[test]
    fn bare_urls_outside_code_become_links() {
        let cases = [
            (
                "see https://x.dev/a?b=1&amp;c=2.",
                "see <https://x.dev/a?b=1&amp;c=2>.",
            ),
            ("(http://x.dev/a_(b))", "(<http://x.dev/a_(b)>)"),
            ("(https://x.dev)", "(<https://x.dev>)"),
            (
                "`https://x.dev` ```\nhttps://x.dev\n``` https://y",
                "`https://x.dev` ```\nhttps://x.dev\n``` <https://y>",
            ),
            (
                "<https://x.dev|x> and <https://y.dev>",
                "<https://x.dev|x> and <https://y.dev>",
            ),
            (
                "`@mastra/core` ünï https://z",
                "`@mastra/core` ünï <https://z>",
            ),
        ];
        for (input, want) in cases {
            assert_eq!(link_urls(input), want, "{input}");
        }
    }
}
