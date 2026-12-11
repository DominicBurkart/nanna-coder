use std::path::Path;

use model::default_model::DEFAULT_MODEL;

fn read(relative: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join(relative);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

fn tags_after(text: &str, marker: &str) -> Vec<String> {
    text.lines()
        .filter(|line| line.contains(marker))
        .filter_map(|line| {
            let rest = &line[line.find(marker)? + marker.len()..];
            let tag: String = rest
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, ':' | '.' | '-' | '_'))
                .collect();
            (!tag.is_empty()).then_some(tag)
        })
        .collect()
}

fn assert_all_default(file: &str, found: Vec<String>) {
    assert!(
        !found.is_empty(),
        "{file}: no default model reference found"
    );
    for tag in found {
        assert_eq!(tag, DEFAULT_MODEL, "{file} disagrees with DEFAULT_MODEL");
    }
}

#[test]
fn default_model_is_a_gemma4_tag() {
    assert!(model::default_model::GEMMA4_TAGS
        .iter()
        .any(|t| DEFAULT_MODEL == format!("gemma4:{t}")));
}

#[test]
fn installer_default_matches() {
    let text = read("scripts/install.sh");
    assert_all_default(
        "scripts/install.sh (MODEL)",
        tags_after(&text, "MODEL=\"${NANNA_MODEL:-")
            .into_iter()
            .map(|t| t.trim_end_matches('}').to_string())
            .collect(),
    );
    assert_all_default(
        "scripts/install.sh (help)",
        tags_after(&text, "Ollama model to pull (default: ")
            .into_iter()
            .map(|t| t.trim_end_matches(';').to_string())
            .collect(),
    );
}

#[test]
fn readme_defaults_match() {
    let text = read("README.md");
    assert_all_default(
        "README.md (installer flag)",
        tags_after(&text, "Pull a different Ollama model (default `"),
    );
    assert_all_default("README.md (ollama pull)", tags_after(&text, "ollama pull "));
    assert_all_default(
        "README.md (agent --model)",
        tags_after(&text, "\"Your task\" --model "),
    );
    assert_all_default(
        "README.md (mcp-serve --model)",
        tags_after(&text, "mcp-serve --model "),
    );
    assert_all_default(
        "README.md (evals)",
        tags_after(&text, "a pulled model (default `"),
    );
}

#[test]
fn workflow_defaults_match() {
    let eval = read(".github/workflows/eval.yml");
    assert_all_default(
        "eval.yml",
        tags_after(&eval, "default: '")
            .into_iter()
            .filter(|t| t.contains(':'))
            .collect(),
    );
    let nightly = read(".github/workflows/install-nightly.yml");
    assert_all_default(
        "install-nightly.yml (input)",
        tags_after(&nightly, "default: \""),
    );
    assert_all_default(
        "install-nightly.yml (env)",
        tags_after(&nightly, "inputs.model || '"),
    );
    let auditor = read(".github/workflows/auditor-eval.yml");
    assert_all_default(
        "auditor-eval.yml",
        tags_after(&auditor, "default: \"")
            .into_iter()
            .filter(|t| t.contains(':'))
            .collect(),
    );
}

#[test]
fn registered_mcp_client_args_match() {
    let text = read("scripts/install.sh");
    assert!(
        text.contains("\"mcp-serve\",\"--model\",$model"),
        "installer no longer registers the MCP client with --model $model"
    );
}

#[test]
fn cli_and_agent_defaults_use_the_constant() {
    let main = read("harness/src/main.rs");
    assert!(
        !main.contains("default_value = \"qwen3:0.6b\""),
        "a CLI subcommand still hardcodes qwen3:0.6b"
    );
    assert!(
        main.matches("default_value = model::default_model::DEFAULT_MODEL")
            .count()
            >= 2
    );
    let agent = read("harness/src/agent/mod.rs");
    assert!(!agent.contains("const DEFAULT_MODEL: &str"));
    let score = read("harness/src/bin/score.rs");
    assert!(!score.contains("\"qwen3:0.6b\")"));
}

fn rust_files(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

#[test]
fn no_production_code_hardcodes_a_small_model_default() {
    let mut files = Vec::new();
    rust_files(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
        &mut files,
    );
    assert!(!files.is_empty());
    let mut offenders = Vec::new();
    for file in files {
        let text = std::fs::read_to_string(&file).unwrap();
        for (n, line) in text.lines().enumerate() {
            if line.trim_start().starts_with("#[cfg(test)]") {
                break;
            }
            let trimmed = line.trim_start();
            if trimmed.starts_with("//") {
                continue;
            }
            if line.contains("\"qwen3:0.6b\"") || line.contains("\"qwen2.5:0.5b\"") {
                offenders.push(format!("{}:{}", file.display(), n + 1));
            }
        }
    }
    assert!(
        offenders.is_empty(),
        "hardcoded model defaults: {offenders:?}"
    );
}
