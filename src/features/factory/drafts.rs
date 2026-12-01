//! Messages an agent wrote for Factory, waiting for the user. `werkbank
//! factory draft` saves one, and `list`, `show`, `edit` and `delete` let an
//! agent manage them; only the Inbox's Factory tab sends one, after the user
//! has read the exact text and pressed `y`.

use std::io::{IsTerminal, Read};
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

use super::prompt::{Factory, SECTION_MAX, TLDR_MAX};
use crate::core::herdr::Herdr;
use crate::core::runner::RealRunner;
use crate::features::daemon::write_atomic;

pub const USAGE: &str = "usage: werkbank factory draft --tldr TEXT < message.txt | factory edit ID [--tldr TEXT] [< message.txt] | factory <list|show ID|delete ID>";

const HELP: &str = "\
werkbank factory draft --tldr TEXT < message.txt   save a new draft, print its id
werkbank factory list                    one line per draft: id, from, TL;DR
werkbank factory show ID                 print a draft's text
werkbank factory edit ID < message.txt   replace a draft's text
werkbank factory edit ID --tldr TEXT     replace its TL;DR (stdin optional)
werkbank factory delete ID               delete a draft

Saves the message on stdin as a draft for Mastra Factory. Nothing is posted:
the draft waits in the Werkbank Inbox's Factory tab until the user reads it
and sends it to Slack. The channel gets only the TL;DR, ending in a thread
emoji, and the message goes in as the first reply in its thread; together
they start one Factory session. Editing or deleting a draft the user has
open closes its preview, so they never send text they didn't read.

Rules:
- One task per draft. Several tasks: run the command once per task.
- The TL;DR is one or two plain sentences, at most 300 characters: what
  Factory should do, not how.
- The message is at most 3000 characters, counted the way Slack does:
  & < > count as &amp; &lt; &gt;, an emoji counts as two, a URL as two more.
  A longer message is refused; shorten it and run again.
- Factory can't see this machine: name repo, branch, files and numbers, and
  link anything it needs. Plain URLs only; <url|text> links are not kept.
- Slack mrkdwn works: *bold*, _italic_, `code`, ``` blocks, - lists.
";

/// A saved draft; `id` is its file name without `.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Draft {
    #[serde(skip)]
    pub id: String,
    pub created_unix_ms: u64,
    /// The checkout the agent ran in, so the user knows who wrote it.
    pub from: String,
    /// The line for the channel; drafts from before TL;DRs have none and go
    /// out as one message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tldr: Option<String>,
    pub text: String,
}

pub fn dir(config_dir: &Path) -> PathBuf {
    config_dir.join("factory-drafts")
}

/// The TL;DR on one line, or why it won't do.
fn tldr_line(tldr: &str) -> Result<String> {
    let line = tldr.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.is_empty() {
        bail!("the TL;DR is empty; give one or two sentences with --tldr");
    }
    let n = line.encode_utf16().count();
    if n > TLDR_MAX {
        bail!("the TL;DR is {n} characters; keep it to one or two sentences, at most {TLDR_MAX}. Nothing was saved.");
    }
    Ok(line)
}

/// `text` trimmed and the length Slack will count, or why it can't be sent.
fn checked<'a>(factory: &Factory, text: &'a str, tldr: Option<&str>) -> Result<(&'a str, usize)> {
    let text = text.trim();
    if text.is_empty() {
        bail!("the message on stdin is empty");
    }
    let Some(message) = factory.compose_draft(text, tldr) else {
        bail!("SLACK_FACTORY_MENTION is not set, so a draft could never be sent; see the Werkbank README");
    };
    if let Some(why) = message.too_long() {
        bail!("{why}. Nothing was saved.");
    }
    Ok((text, message.slack_len()))
}

/// Checks `text` against the limit as it will be sent, then saves it.
/// Returns the file and the length Slack will count.
pub fn save(
    drafts: &Path,
    factory: &Factory,
    text: &str,
    tldr: &str,
    from: &str,
    now_ms: u64,
) -> Result<(PathBuf, usize)> {
    let tldr = tldr_line(tldr)?;
    let (text, len) = checked(factory, text, Some(&tldr))?;
    crate::core::private_dir(drafts)?;
    let id = format!("{now_ms}-{}", std::process::id());
    let path = drafts.join(format!("{id}.json"));
    if path.exists() {
        bail!("{} already exists", path.display());
    }
    let draft = Draft {
        id,
        created_unix_ms: now_ms,
        from: from.to_string(),
        tldr: Some(tldr),
        text: text.to_string(),
    };
    write_atomic(&path, &serde_json::to_vec_pretty(&draft)?)?;
    Ok((path, len))
}

/// One draft by id; an id that isn't one of ours is refused.
pub fn get(drafts: &Path, id: &str) -> Result<Draft> {
    let path = path_of(drafts, id)?;
    let bytes = std::fs::read(&path).with_context(|| format!("no draft {id}"))?;
    let mut d: Draft =
        serde_json::from_slice(&bytes).with_context(|| format!("reading {}", path.display()))?;
    d.id = id.to_string();
    Ok(d)
}

/// Replaces a draft's text, its TL;DR, or both, checked like a new one; it
/// keeps its place. Returns the length Slack will count.
pub fn edit(
    drafts: &Path,
    factory: &Factory,
    id: &str,
    text: Option<&str>,
    tldr: Option<&str>,
) -> Result<usize> {
    let mut draft = get(drafts, id)?;
    if let Some(t) = tldr {
        draft.tldr = Some(tldr_line(t)?);
    }
    let text = text.unwrap_or(&draft.text).to_string();
    let (text, len) = checked(factory, &text, draft.tldr.as_deref())?;
    draft.text = text.to_string();
    write_atomic(&path_of(drafts, id)?, &serde_json::to_vec_pretty(&draft)?)?;
    Ok(len)
}

/// Every readable draft, oldest first; a file that doesn't parse is skipped.
pub fn list(drafts: &Path) -> Vec<Draft> {
    let Ok(entries) = std::fs::read_dir(drafts) else {
        return Vec::new();
    };
    let mut out: Vec<Draft> = entries
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            let id = name.strip_suffix(".json")?;
            if !valid_id(id) {
                return None;
            }
            let mut d: Draft = serde_json::from_slice(&std::fs::read(e.path()).ok()?).ok()?;
            d.id = id.to_string();
            Some(d)
        })
        .collect();
    out.sort_by(|a, b| (a.created_unix_ms, &a.id).cmp(&(b.created_unix_ms, &b.id)));
    out
}

/// Deletes one draft; an id that isn't one of ours is refused.
pub fn remove(drafts: &Path, id: &str) -> Result<()> {
    let path = path_of(drafts, id)?;
    std::fs::remove_file(&path).with_context(|| format!("removing draft {id}"))
}

fn path_of(drafts: &Path, id: &str) -> Result<PathBuf> {
    if !valid_id(id) {
        bail!("not a draft id: {id}");
    }
    Ok(drafts.join(format!("{id}.json")))
}

/// `<unix ms>-<pid>`: digits and one dash, so it can't leave the dir.
fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.chars().all(|c| c.is_ascii_digit() || c == '-')
}

/// `werkbank factory …`, run by an agent from its own shell.
pub fn run(args: &[String]) -> Result<()> {
    let mut args: Vec<&str> = args.iter().map(String::as_str).collect();
    if matches!(args[..], [_, "--help" | "-h"] | ["--help" | "-h"]) {
        print!("{HELP}");
        return Ok(());
    }
    let mut tldr = None;
    if let Some(i) = args.iter().position(|a| *a == "--tldr") {
        let Some(value) = args.get(i + 1) else {
            bail!(USAGE);
        };
        tldr = Some(value.to_string());
        args.drain(i..=i + 1);
    }
    if args[..] == ["draft"] && tldr.is_none() {
        bail!("a draft needs --tldr \"one or two sentences\": the channel shows only that, and the message goes in its thread");
    }
    let ok = match args[..] {
        ["draft"] => tldr.is_some(),
        ["edit", _] => true,
        ["list"] | ["show" | "delete", _] => tldr.is_none(),
        _ => false,
    };
    if !ok {
        bail!(USAGE);
    }
    // An agent's pane isn't a plugin context: ask Herdr where our config is,
    // so the `.env` and factory.json lookups below find it too.
    if std::env::var_os("HERDR_PLUGIN_CONFIG_DIR").is_none() {
        let dir = Herdr::new(RealRunner::default()).plugin_config_dir("werkbank")?;
        std::env::set_var("HERDR_PLUGIN_CONFIG_DIR", dir);
    }
    let drafts = dir(Path::new(&crate::core::env("HERDR_PLUGIN_CONFIG_DIR")));
    match args[..] {
        ["list"] => {
            for d in list(&drafts) {
                let first = d.text.lines().next().unwrap_or_default();
                println!(
                    "{}  from {}  {}",
                    d.id,
                    d.from,
                    d.tldr.as_deref().unwrap_or(first)
                );
            }
        }
        ["show", id] => println!("{}", get(&drafts, id)?.text),
        ["delete", id] => {
            remove(&drafts, id)?;
            println!("Draft {id} deleted.");
        }
        ["edit", id] => {
            // `--tldr` alone keeps the text; then stdin may be empty or a terminal.
            let text = if tldr.is_some() && std::io::stdin().is_terminal() {
                String::new()
            } else {
                stdin()?
            };
            let text = (tldr.is_none() || !text.trim().is_empty()).then_some(text.as_str());
            let len = edit(&drafts, &Factory::load(), id, text, tldr.as_deref())?;
            println!("Draft {id} updated ({len}/{SECTION_MAX} characters). Nothing was posted.");
        }
        _ => {
            let from = std::env::current_dir()
                .ok()
                .and_then(|d| d.file_name().map(|n| n.to_string_lossy().into_owned()))
                .unwrap_or_default();
            let (path, len) = save(
                &drafts,
                &Factory::load(),
                &stdin()?,
                tldr.as_deref().unwrap_or_default(),
                &from,
                crate::core::unix_ms(),
            )?;
            let id = path.file_stem().unwrap_or_default().to_string_lossy();
            println!(
                "Draft {id} saved ({len}/{SECTION_MAX} characters). Nothing was posted: it waits in the Werkbank Inbox's Factory tab until the user sends it."
            );
        }
    }
    Ok(())
}

fn stdin() -> Result<String> {
    let mut text = String::new();
    std::io::stdin()
        .read_to_string(&mut text)
        .context("reading the message from stdin")?;
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn factory() -> Factory {
        Factory::from_file(None, Some("U0FACTORY".into()))
    }

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("werkbank-drafts-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn saves_lists_oldest_first_and_removes() {
        let d = tmp("roundtrip");
        let (path, len) = save(&d, &factory(), "  second\n", "do it", "repo-b", 20).unwrap();
        assert_eq!(
            len,
            "second".len(),
            "the task goes in the thread, without the mention"
        );
        save(&d, &factory(), "first & more", "do it", "repo-a", 10).unwrap();
        std::fs::write(d.join("junk.json"), "{}").unwrap();
        std::fs::write(d.join(".1-1.json.9.tmp"), "{}").unwrap();
        let all = list(&d);
        assert_eq!(
            all.iter()
                .map(|x| (x.from.as_str(), x.text.as_str()))
                .collect::<Vec<_>>(),
            [("repo-a", "first & more"), ("repo-b", "second")]
        );
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&d), 0o700);
        assert_eq!(mode(&path), 0o600);
        remove(&d, &all[0].id).unwrap();
        assert_eq!(list(&d).len(), 1);
        assert!(remove(&d, "../x").is_err());
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn refuses_too_long_empty_or_unsendable_and_saves_nothing() {
        let d = tmp("refuse");
        let room = SECTION_MAX;
        let err = save(&d, &factory(), &"a".repeat(room + 1), "do it", "r", 1)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("3001") && err.contains("Nothing was saved"),
            "{err}"
        );
        assert!(save(&d, &factory(), " \n", "do it", "r", 1).is_err());
        let no_mention = Factory::from_file(None, None);
        let err = save(&d, &no_mention, "hi", "do it", "r", 1)
            .unwrap_err()
            .to_string();
        assert!(err.contains("SLACK_FACTORY_MENTION"), "{err}");
        assert!(!d.exists());
        assert!(save(&d, &factory(), &"a".repeat(room), "do it", "r", 1).is_ok());
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn edit_replaces_the_text_in_place_and_checks_it_like_a_new_draft() {
        let d = tmp("edit");
        let (path, _) = save(&d, &factory(), "old", "do it", "repo-a", 10).unwrap();
        save(&d, &factory(), "later", "do it", "repo-b", 20).unwrap();
        let id = path.file_stem().unwrap().to_str().unwrap().to_string();
        let len = edit(&d, &factory(), &id, Some("  new\ntext \n"), None).unwrap();
        assert_eq!(len, "new\ntext".len());
        let got = get(&d, &id).unwrap();
        assert_eq!(
            (got.text.as_str(), got.from.as_str(), got.created_unix_ms),
            ("new\ntext", "repo-a", 10)
        );
        assert_eq!(list(&d)[0].id, id, "keeps its place");
        let room = SECTION_MAX;
        assert!(edit(&d, &factory(), &id, Some(&"a".repeat(room + 1)), None).is_err());
        assert!(edit(&d, &factory(), &id, Some(" "), None).is_err());
        assert_eq!(
            get(&d, &id).unwrap().text,
            "new\ntext",
            "a refused edit keeps it"
        );
        assert!(
            edit(&d, &factory(), "1-1", Some("x"), None).is_err(),
            "no such draft"
        );
        assert!(get(&d, "../x").is_err());
        assert!(!d.join("1-1.json").exists());
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_missing_dir_lists_nothing() {
        assert!(list(&tmp("missing")).is_empty());
    }

    #[test]
    fn the_tldr_is_one_short_line_and_edits_alone() {
        let d = tmp("tldr");
        let (path, _) = save(&d, &factory(), "task", " Fix  the\ncache. ", "r", 1).unwrap();
        let id = path.file_stem().unwrap().to_str().unwrap().to_string();
        assert_eq!(
            get(&d, &id).unwrap().tldr.as_deref(),
            Some("Fix the cache.")
        );
        assert!(save(&d, &factory(), "task", " \n", "r", 2).is_err());
        let err = save(&d, &factory(), "task", &"a".repeat(TLDR_MAX + 1), "r", 3)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("301") && err.contains("Nothing was saved"),
            "{err}"
        );
        edit(&d, &factory(), &id, None, Some("Other.")).unwrap();
        let got = get(&d, &id).unwrap();
        assert_eq!(
            (got.tldr.as_deref(), got.text.as_str()),
            (Some("Other."), "task")
        );
        edit(&d, &factory(), &id, Some("new task"), None).unwrap();
        assert_eq!(get(&d, &id).unwrap().tldr.as_deref(), Some("Other."));
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_draft_from_before_tldrs_still_loads_and_goes_out_as_one_message() {
        let d = tmp("legacy");
        crate::core::private_dir(&d).unwrap();
        std::fs::write(
            d.join("5-5.json"),
            r#"{"created_unix_ms":5,"from":"r","text":"old"}"#,
        )
        .unwrap();
        let old = get(&d, "5-5").unwrap();
        assert_eq!(old.tldr, None);
        let m = factory()
            .compose_draft(&old.text, old.tldr.as_deref())
            .unwrap();
        assert_eq!(
            (m.body, m.thread),
            (
                format!("<@U0FACTORY> old\n{}", super::super::prompt::SESSION_NOTE),
                None
            )
        );
        std::fs::remove_dir_all(&d).unwrap();
    }
}
