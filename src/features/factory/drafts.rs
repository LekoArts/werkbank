//! Messages an agent wrote for Factory, waiting for the user. `werkbank
//! factory draft` saves one, and `list`, `show`, `edit` and `delete` let an
//! agent manage them; only the Inbox's Factory tab sends one, after the user
//! has read the exact text and pressed `y`.

use std::io::Read;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

use super::prompt::{Factory, SECTION_MAX};
use crate::core::herdr::Herdr;
use crate::core::runner::RealRunner;
use crate::features::daemon::write_atomic;

pub const USAGE: &str =
    "usage: werkbank factory <draft|edit ID> < message.txt | factory <list|show ID|delete ID>";

const HELP: &str = "\
werkbank factory draft < message.txt     save a new draft, print its id
werkbank factory list                    one line per draft: id, from, first line
werkbank factory show ID                 print a draft's text
werkbank factory edit ID < message.txt   replace a draft's text
werkbank factory delete ID               delete a draft

Saves the message on stdin as a draft for Mastra Factory. Nothing is posted:
the draft waits in the Werkbank Inbox's Factory tab until the user reads it
and sends it to Slack, where it starts one Factory session. Editing or
deleting a draft the user has open closes its preview, so they never send
text they didn't read.

Rules:
- One task per draft. Several tasks: run the command once per task.
- At most 3000 characters, counted the way Slack does: the bot mention is
  added in front, & < > count as &amp; &lt; &gt;, an emoji counts as two.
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
    pub text: String,
}

pub fn dir(config_dir: &Path) -> PathBuf {
    config_dir.join("factory-drafts")
}

/// `text` trimmed and the length Slack will count, or why it can't be sent.
fn checked<'a>(factory: &Factory, text: &'a str) -> Result<(&'a str, usize)> {
    let text = text.trim();
    if text.is_empty() {
        bail!("the message on stdin is empty");
    }
    let Some(message) = factory.compose_draft(text) else {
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
    from: &str,
    now_ms: u64,
) -> Result<(PathBuf, usize)> {
    let (text, len) = checked(factory, text)?;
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

/// Replaces a draft's text, checked like a new one; it keeps its place.
/// Returns the length Slack will count.
pub fn edit(drafts: &Path, factory: &Factory, id: &str, text: &str) -> Result<usize> {
    let mut draft = get(drafts, id)?;
    let (text, len) = checked(factory, text)?;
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
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    if matches!(args[..], [_, "--help" | "-h"] | ["--help" | "-h"]) {
        print!("{HELP}");
        return Ok(());
    }
    if !matches!(
        args[..],
        ["draft" | "list"] | ["show" | "edit" | "delete", _]
    ) {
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
                println!("{}  from {}  {first}", d.id, d.from);
            }
        }
        ["show", id] => println!("{}", get(&drafts, id)?.text),
        ["delete", id] => {
            remove(&drafts, id)?;
            println!("Draft {id} deleted.");
        }
        ["edit", id] => {
            let len = edit(&drafts, &Factory::load(), id, &stdin()?)?;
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
        let (path, len) = save(&d, &factory(), "  second\n", "repo-b", 20).unwrap();
        assert_eq!(len, "<@U0FACTORY> second".len());
        save(&d, &factory(), "first & more", "repo-a", 10).unwrap();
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
        let room = SECTION_MAX - "<@U0FACTORY> ".len();
        let err = save(&d, &factory(), &"a".repeat(room + 1), "r", 1)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("3001") && err.contains("Nothing was saved"),
            "{err}"
        );
        assert!(save(&d, &factory(), " \n", "r", 1).is_err());
        let no_mention = Factory::from_file(None, None);
        let err = save(&d, &no_mention, "hi", "r", 1).unwrap_err().to_string();
        assert!(err.contains("SLACK_FACTORY_MENTION"), "{err}");
        assert!(!d.exists());
        assert!(save(&d, &factory(), &"a".repeat(room), "r", 1).is_ok());
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn edit_replaces_the_text_in_place_and_checks_it_like_a_new_draft() {
        let d = tmp("edit");
        let (path, _) = save(&d, &factory(), "old", "repo-a", 10).unwrap();
        save(&d, &factory(), "later", "repo-b", 20).unwrap();
        let id = path.file_stem().unwrap().to_str().unwrap().to_string();
        let len = edit(&d, &factory(), &id, "  new\ntext \n").unwrap();
        assert_eq!(len, "<@U0FACTORY> new\ntext".len());
        let got = get(&d, &id).unwrap();
        assert_eq!(
            (got.text.as_str(), got.from.as_str(), got.created_unix_ms),
            ("new\ntext", "repo-a", 10)
        );
        assert_eq!(list(&d)[0].id, id, "keeps its place");
        let room = SECTION_MAX - "<@U0FACTORY> ".len();
        assert!(edit(&d, &factory(), &id, &"a".repeat(room + 1)).is_err());
        assert!(edit(&d, &factory(), &id, " ").is_err());
        assert_eq!(
            get(&d, &id).unwrap().text,
            "new\ntext",
            "a refused edit keeps it"
        );
        assert!(edit(&d, &factory(), "1-1", "x").is_err(), "no such draft");
        assert!(get(&d, "../x").is_err());
        assert!(!d.join("1-1.json").exists());
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_missing_dir_lists_nothing() {
        assert!(list(&tmp("missing")).is_empty());
    }
}
