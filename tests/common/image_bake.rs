//! tests/fixtures/image-bake.json: the fcvm commands of a service that bakes VM images.

use anyhow::{Context, Result};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Deserialize)]
pub struct List {
    pub env: BTreeMap<String, String>,
    commands: BTreeMap<String, Listed>,
}

#[derive(Deserialize)]
pub struct Listed {
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    pub args: Vec<String>,
    /// The test that runs it, when that is not tests/test_image_bake.rs.
    test: Option<String>,
}

impl List {
    pub fn read() -> Result<Self> {
        let list = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/image-bake.json"
        );
        let list = std::fs::read_to_string(list).with_context(|| format!("reading {list}"))?;
        Ok(serde_json::from_str(&list)?)
    }

    pub fn command(&self, step: &str) -> Result<&Listed> {
        self.commands
            .get(step)
            .with_context(|| format!("{step} is not in the list"))
    }

    /// The commands that `test` runs, None being tests/test_image_bake.rs.
    pub fn run_by(&self, test: Option<&str>) -> BTreeSet<String> {
        let own = self
            .commands
            .iter()
            .filter(|(_, listed)| listed.test.as_deref() == test);
        own.map(|(step, _)| step.clone()).collect()
    }
}

/// `text` with the value of each `{WORD}` in it.
pub fn fill<'a>(text: &str, words: impl IntoIterator<Item = (&'a str, &'a str)>) -> Result<String> {
    let mut filled = text.to_string();
    for (word, value) in words {
        filled = filled.replace(&format!("{{{word}}}"), value);
    }
    anyhow::ensure!(!filled.contains('{'), "no value for {filled}");
    Ok(filled)
}
