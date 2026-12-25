//! The examples in the documentation must work.
#![expect(clippy::unwrap_used)]

use pulih::config::Config;
use std::path::Path;

fn blocks(text: &str) -> Vec<&str> {
    text.split("```yaml\n")
        .skip(1)
        .map(|b| b.split("```").next().unwrap())
        .collect()
}

#[test]
fn configuration_examples() {
    let all = [
        include_str!("../README.md"),
        include_str!("../docs/configuration.md"),
        include_str!("../docs/server.md"),
    ];
    let blocks: Vec<&str> = all.into_iter().flat_map(blocks).collect();
    assert_eq!(blocks.len(), 16);
    for block in blocks {
        // Files with secrets do not exist here.
        let block = block.replace("${file:/run/secrets/", "${");
        Config::parse_with(&block, Path::new(""), &|name| {
            Some(if name.ends_with("WEBHOOK_URL") {
                "https://example.com".into()
            } else if name.ends_with("URL") {
                "postgres://me:secret@db/shop".into()
            } else {
                "secret".into()
            })
        })
        .map_err(|e| format!("{e:#}\n{block}"))
        .unwrap();
    }
}

#[test]
fn links_between_documents() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    for name in [
        "README.md",
        "CONTRIBUTING.md",
        "SECURITY.md",
        "docs/ai-guide.md",
        "docs/configuration.md",
        "docs/deployment.md",
        "docs/restore.md",
        "docs/security.md",
        "docs/server.md",
    ] {
        let file = root.join(name);
        let text = std::fs::read_to_string(&file).unwrap();
        for link in text.split("](").skip(1) {
            let link = link.split(')').next().unwrap();
            if link.starts_with("http") {
                continue;
            }
            let (path, anchor) = link.split_once('#').unwrap_or((link, ""));
            let target = if path.is_empty() {
                file.clone()
            } else {
                file.parent().unwrap().join(path)
            };
            assert!(target.exists(), "{name}: {link}");
            if !anchor.is_empty() {
                let text = std::fs::read_to_string(target).unwrap();
                let found = text.lines().filter(|l| l.starts_with('#')).any(|l| {
                    let title = l.trim_start_matches('#').trim().to_lowercase();
                    title.replace(' ', "-").replace([',', '\'', '?'], "") == anchor
                });
                assert!(found, "{name}: {link}");
            }
        }
    }
}
