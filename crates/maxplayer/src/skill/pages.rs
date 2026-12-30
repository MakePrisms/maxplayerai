//! The skill pages this binary carries, so an installed maxplayer reads the docs of its own
//! version (`maxplayer skill show <name>`) and never those of a newer one on the website.
//!
//! The pages are the source files in `web/app/.well-known/skills/`, compiled in on every build.
//! `index.json` decides which pages exist; [`TEXTS`] must name each one, because `include_str!`
//! needs a literal path. A test holds the two together. The Docker builds see only these files of
//! `web/`: see `.dockerignore`.

use std::sync::OnceLock;

use serde::Deserialize;

use super::versions::Version;

const INDEX: &str = include_str!("../../../../web/app/.well-known/skills/index.json");

macro_rules! texts {
    ($($dir:literal),* $(,)?) => {
        &[$((
            $dir,
            include_str!(concat!(
                "../../../../web/app/.well-known/skills/",
                $dir,
                "/skill.md"
            )),
        )),*]
    };
}

/// Folder name and text of every page.
const TEXTS: &[(&str, &str)] = texts![
    "buyer-operate",
    "claude-cloud-operate",
    "debug-buying",
    "debug-selling",
    "default",
    "dots-operate",
    "grok-bot-operate",
    "instinct-operate",
    "mint-and-trade",
    "multi-turn-buying",
    "muse-operate",
    "seller-hook",
    "seller-operate",
    "seller-tool-onboarding",
    "swarm-buyer",
    "swarm-join",
    "team-operate",
    "team-setup",
];

/// The orientation page's folder. Its `name` is `maxplayer-overview`, the only page whose two
/// names differ in more than the prefix.
const OVERVIEW_DIR: &str = "default";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Page {
    /// Folder name, e.g. `team-setup`.
    pub dir: String,
    /// The page's `name`, e.g. `maxplayer-team-setup`.
    pub name: String,
    pub description: String,
    pub version: Version,
    pub text: &'static str,
}

impl Page {
    /// What to type after `maxplayer skill show`: the page's name without the prefix.
    pub fn short_name(&self) -> &str {
        self.name
            .strip_prefix(super::versions::NAME_PREFIX)
            .unwrap_or(&self.name)
    }

    /// The same page on the website, which serves the latest stable release's text.
    pub fn url(&self) -> String {
        format!(
            "{}/.well-known/skills/{}/skill.md",
            super::SITE_BASE,
            self.dir
        )
    }
}

/// `/.well-known/skills/team-setup/skill.md` → `team-setup`.
fn dir_of(path: &str) -> Option<&str> {
    path.strip_prefix("/.well-known/skills/")?
        .strip_suffix("/skill.md")
}

fn build(index: &str, texts: &'static [(&'static str, &'static str)]) -> Result<Vec<Page>, String> {
    #[derive(Deserialize)]
    struct Index {
        skills: Vec<Entry>,
    }
    #[derive(Deserialize)]
    struct Entry {
        name: String,
        description: String,
        path: String,
        version: Version,
    }
    let index: Index = serde_json::from_str(index).map_err(|e| format!("index.json: {e}"))?;
    index
        .skills
        .into_iter()
        .map(|entry| {
            let dir = dir_of(&entry.path)
                .ok_or_else(|| format!("{}: unexpected path {}", entry.name, entry.path))?;
            let (_, text) = texts
                .iter()
                .find(|(name, _)| *name == dir)
                .ok_or_else(|| format!("{dir} is in index.json but not in pages::TEXTS"))?;
            Ok(Page {
                dir: dir.to_owned(),
                name: entry.name,
                description: entry.description,
                version: entry.version,
                text,
            })
        })
        .collect()
}

/// Every page, in the order of `index.json`.
pub fn all() -> &'static [Page] {
    static PAGES: OnceLock<Vec<Page>> = OnceLock::new();
    PAGES.get_or_init(|| {
        // Both inputs are compiled in, so this holds for a binary or it does not: the tests below
        // decide it before a release does.
        build(INDEX, TEXTS).expect("the compiled-in skill pages match their index")
    })
}

/// The page `raw` names: its folder, its `name` with or without the prefix, or a link to it as the
/// pages write them (`/.well-known/skills/team-setup/skill.md#anchor`, with or without the site).
pub fn find(raw: &str) -> Option<&'static Page> {
    let mut wanted = raw.trim();
    if let Some(end) = wanted.find(['#', '?']) {
        wanted = &wanted[..end];
    }
    let path = wanted.strip_prefix(super::SITE_BASE).unwrap_or(wanted);
    if path == "/skill.md" {
        wanted = OVERVIEW_DIR;
    } else if let Some(dir) = dir_of(path) {
        wanted = dir;
    }
    let prefix = super::versions::NAME_PREFIX;
    let name = format!("{prefix}{}", wanted.strip_prefix(prefix).unwrap_or(wanted));
    let name = super::versions::current_name(&name);
    all()
        .iter()
        .find(|page| wanted == page.dir || name == page.name)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn skills_dir() -> std::path::PathBuf {
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../web/app/.well-known/skills")
    }

    // A new page that is in the index but not in the table fails here (and `all` would panic).
    // Compared with the files on disk, so a table row cannot carry another page's text either.
    #[test]
    fn every_page_of_the_index_is_compiled_in_with_the_same_bytes() {
        let pages = build(INDEX, TEXTS).unwrap();
        assert!(!pages.is_empty());
        for page in &pages {
            let file = skills_dir().join(&page.dir).join("skill.md");
            let source = std::fs::read(&file).unwrap();
            assert!(page.text.as_bytes() == source, "{} differs", page.dir);
        }
        let mut dirs: Vec<_> = pages.iter().map(|page| page.dir.as_str()).collect();
        dirs.sort_unstable();
        let table: Vec<_> = TEXTS.iter().map(|(dir, _)| *dir).collect();
        assert_eq!(table, dirs, "one table row per index entry, sorted");
    }

    #[test]
    fn an_index_entry_without_a_table_row_is_an_error() {
        let index = r#"{"skills":[{"name":"maxplayer-new","description":"d",
            "path":"/.well-known/skills/new/skill.md","version":"2026-12-29.1"}]}"#;
        let error = build(index, TEXTS).unwrap_err();
        assert!(
            error.contains("new is in index.json but not in pages::TEXTS"),
            "{error}"
        );
    }

    #[test]
    fn a_page_is_found_by_folder_name_or_link() {
        for page in all() {
            for raw in [
                page.dir.clone(),
                page.name.clone(),
                page.short_name().to_owned(),
                page.url(),
                format!("/.well-known/skills/{}/skill.md#some-anchor", page.dir),
            ] {
                assert_eq!(find(&raw), Some(page), "{raw}");
            }
        }
        for raw in [
            "default",
            "overview",
            "maxplayer-overview",
            "marketplace",
            "maxplayer-marketplace",
            "maxplayer-default",
            "https://www.maxplayer.ai/skill.md",
        ] {
            assert_eq!(find(raw).unwrap().dir, "default", "{raw}");
        }
        for raw in [
            "",
            "nope",
            "../etc",
            "team-setup/skill.md",
            "maxplayer-",
            "/",
        ] {
            assert_eq!(find(raw), None, "{raw:?}");
        }
    }

    // An agent can arrive at any page from a link or an old note, so each one names its own
    // command right below its title.
    #[test]
    fn every_page_names_its_own_command_below_its_title() {
        for page in all() {
            let mut lines = page
                .text
                .lines()
                .skip_while(|line| !line.starts_with("# "))
                .skip(1)
                .filter(|line| !line.is_empty());
            let want = format!(
                "Is maxplayer installed? Run `maxplayer skill show {}`.",
                page.short_name()
            );
            let got = lines.next().unwrap_or_default();
            assert!(
                got.starts_with(&want),
                "{}: {got:?} is not {want:?}",
                page.dir
            );
        }
    }

    // `docker build` compiles this crate with `.dockerignore` applied, and no PR check builds the
    // images: without this rule the release fails, not the PR. Last, because the last match wins.
    #[test]
    fn the_docker_build_context_keeps_the_pages() {
        let file = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.dockerignore");
        let text = std::fs::read_to_string(file).unwrap();
        let last = text
            .lines()
            .map(str::trim)
            .rfind(|line| !line.is_empty() && !line.starts_with('#'));
        assert_eq!(last, Some("!web/app/.well-known"));
    }
}
