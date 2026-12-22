#![cfg(unix)]

use harness::model_lifecycle::{
    HostFacts, Launch, LifecycleConfig, LifecycleError, LockDomain, ModelKey, ModelSpec,
    NamedVolume, DOMAIN_LABEL, MANAGED_LABEL, MODEL_LABEL, SPEC_LABEL,
};
use proptest::prelude::*;
use proptest::test_runner::{TestCaseError, TestCaseResult, TestRunner};
use serial_test::serial;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::Barrier;
use std::time::{Duration, Instant};
use tempfile::TempDir;

const DEADLINE: Duration = Duration::from_secs(120);
const LOCK_DIR_NAME: &str = "nanna-model-lifecycle";

fn bounded<T: Send + 'static>(body: impl FnOnce() -> T + Send + 'static) -> T {
    let (done, wait) = mpsc::channel();
    let worker = std::thread::spawn(move || {
        let _ = done.send(body());
    });
    match wait.recv_timeout(DEADLINE) {
        Ok(value) => value,
        Err(RecvTimeoutError::Timeout) => panic!("test body exceeded {DEADLINE:?}"),
        Err(RecvTimeoutError::Disconnected) => match worker.join() {
            Err(payload) => std::panic::resume_unwind(payload),
            Ok(()) => panic!("test body ended without a result"),
        },
    }
}

fn check<S>(strategy: S, property: impl Fn(S::Value) -> TestCaseResult + Send + 'static)
where
    S: Strategy + Send + 'static,
{
    bounded(move || {
        let mut runner = TestRunner::new(ProptestConfig {
            cases: 128,
            max_shrink_iters: 256,
            failure_persistence: None,
            ..ProptestConfig::default()
        });
        if let Err(error) = runner.run(&strategy, property) {
            panic!("{error}");
        }
    });
}

fn fnv1a_128(bytes: &[u8]) -> u128 {
    bytes.iter().fold(
        0x6c62_272e_07bb_0142_62b8_2175_6295_c58d_u128,
        |hash, byte| {
            (hash ^ u128::from(*byte)).wrapping_mul(0x0000_0000_0100_0000_0000_0000_0000_013b)
        },
    )
}

fn expected_container_name(key: &str) -> String {
    let slug: String = key
        .chars()
        .take(40)
        .map(|c| {
            if c.is_ascii_lowercase() || c.is_ascii_digit() {
                c
            } else {
                '-'
            }
        })
        .collect();
    format!("nanna-model-{slug}-{:032x}", fnv1a_128(key.as_bytes()))
}

fn parsed(input: &str) -> ModelKey {
    match ModelKey::parse(input) {
        Ok(key) => key,
        Err(error) => panic!("{input:?} was rejected: {error}"),
    }
}

fn assert_parses(cases: &[(&str, &str)]) {
    for (input, canonical) in cases {
        assert_eq!(parsed(input).as_str(), *canonical, "input {input:?}");
    }
}

fn assert_invalid_model(inputs: &[&str]) {
    for input in inputs {
        let result = ModelKey::parse(input);
        assert!(
            matches!(result, Err(LifecycleError::InvalidModel(_))),
            "input {input:?} gave {result:?}"
        );
    }
}

fn plain_segment() -> impl Strategy<Value = String> {
    "[A-Za-z0-9_][A-Za-z0-9._-]{0,11}".prop_filter("reserved prefix segment", |segment| {
        !segment.eq_ignore_ascii_case("library")
            && !segment.eq_ignore_ascii_case("registry.ollama.ai")
    })
}

#[derive(Debug, Clone)]
struct GeneratedName {
    input: String,
    canonical: String,
}

fn generated_name() -> impl Strategy<Value = GeneratedName> {
    let prefixes = proptest::collection::vec(
        prop_oneof![
            Just("library/".to_string()),
            Just("LIBRARY/".to_string()),
            Just("registry.ollama.ai/".to_string()),
            Just("Registry.Ollama.AI/".to_string()),
        ],
        0..4,
    );
    let port = proptest::option::of(1u16..);
    let segments = proptest::collection::vec(plain_segment(), 1..4);
    let tag = proptest::option::of("[A-Za-z0-9_][A-Za-z0-9._-]{0,11}");
    (prefixes, port, segments, tag).prop_map(|(prefixes, port, segments, tag)| {
        let mut body = segments.join("/");
        if let Some(port) = port.filter(|_| prefixes.is_empty()) {
            body = format!("host.example:{port}/{body}");
        }
        if let Some(tag) = &tag {
            body = format!("{body}:{tag}");
        }
        let input = format!("{}{body}", prefixes.concat());
        let mut canonical = body.to_ascii_lowercase();
        if tag.is_none() {
            canonical.push_str(":latest");
        }
        GeneratedName { input, canonical }
    })
}

fn hostile_input() -> impl Strategy<Value = String> {
    prop_oneof![
        any::<String>(),
        "[A-Za-z0-9._:/-]{0,40}",
        "(library/|registry\\.ollama\\.ai/|\\.\\./|/|:|-|a|B|1){0,12}",
    ]
}

#[test]
fn c1_appends_latest_when_the_last_segment_has_no_tag() {
    bounded(|| {
        assert_parses(&[
            ("llama3", "llama3:latest"),
            ("a", "a:latest"),
            ("llama3:8b", "llama3:8b"),
            ("llama3:latest", "llama3:latest"),
            ("team/model", "team/model:latest"),
            ("hf.co/org/model-gguf:q4_k_m", "hf.co/org/model-gguf:q4_k_m"),
            ("a_b.c-d:e_f.g-h", "a_b.c-d:e_f.g-h"),
        ]);
    });
}

#[test]
fn c1_lowercases_ascii() {
    bounded(|| {
        assert_parses(&[
            ("LLAMA3:8B", "llama3:8b"),
            ("Qwen2.5:0.5B-Instruct", "qwen2.5:0.5b-instruct"),
            ("HF.co/Org/Model:Q4_K_M", "hf.co/org/model:q4_k_m"),
            ("LocalHost:5000/Foo", "localhost:5000/foo:latest"),
        ]);
    });
}

#[test]
fn c1_strips_leading_registry_and_library_prefixes_repeatedly() {
    bounded(|| {
        assert_parses(&[
            ("library/llama3", "llama3:latest"),
            ("registry.ollama.ai/llama3", "llama3:latest"),
            ("registry.ollama.ai/library/llama3:8b", "llama3:8b"),
            ("library/library/llama3", "llama3:latest"),
            (
                "registry.ollama.ai/registry.ollama.ai/library/x",
                "x:latest",
            ),
            ("library/registry.ollama.ai/library/x:1", "x:1"),
            ("REGISTRY.OLLAMA.AI/LIBRARY/X", "x:latest"),
            ("registry.ollama.ai/team/model", "team/model:latest"),
        ]);
    });
}

#[test]
fn c1_strips_only_whole_leading_segments() {
    bounded(|| {
        assert_parses(&[
            ("library", "library:latest"),
            ("library:7b", "library:7b"),
            ("team/library/x", "team/library/x:latest"),
            (
                "example.com/registry.ollama.ai/x",
                "example.com/registry.ollama.ai/x:latest",
            ),
            ("mylibrary/x", "mylibrary/x:latest"),
            ("libraryx/x", "libraryx/x:latest"),
            ("x/library", "x/library:latest"),
        ]);
    });
}

#[test]
fn c1_allows_a_registry_port_in_the_first_segment_only() {
    bounded(|| {
        assert_parses(&[
            ("localhost:5000/foo", "localhost:5000/foo:latest"),
            ("localhost:5000/foo/bar", "localhost:5000/foo/bar:latest"),
            ("localhost:5000/foo:v1", "localhost:5000/foo:v1"),
        ]);
        assert_invalid_model(&["a/b:1/c", "host/a:5000/model", "a:1/b:2/c"]);
    });
}

#[test]
fn c1_rejects_empty_and_over_length_input() {
    bounded(|| {
        let too_long = "a".repeat(256);
        let tagged_too_long = format!("{}:b", "a".repeat(254));
        let far_too_long = "a".repeat(100_000);
        let long_prefix = format!("{}x:1", "library/".repeat(40));
        assert_invalid_model(&["", &too_long, &tagged_too_long, &far_too_long, &long_prefix]);

        let longest = format!("{}:b", "a".repeat(253));
        assert_eq!(longest.len(), 255);
        assert_eq!(parsed(&longest).as_str(), longest);
    });
}

#[test]
fn c1_rejects_characters_outside_the_allowed_set() {
    bounded(|| {
        assert_invalid_model(&[
            " ",
            "llama 3",
            " llama3",
            "llama3 ",
            "llama3\n",
            "llama3\0",
            "llama3\t",
            "llama@sha256",
            "a+b",
            "a\\b",
            "a?b",
            "a*b",
            "a#b",
            "a%2fb",
            "a=b",
            "a,b",
            "a;b",
            "a$b",
            "a\"b",
            "a'b",
            "mod\u{e9}le",
            "\u{212a}elvin",
            "\u{ff41}",
            "\u{130}",
        ]);
    });
}

#[test]
fn c1_rejects_empty_dot_and_dash_segments() {
    bounded(|| {
        assert_invalid_model(&[
            "/", "/a", "a/", "a//b", ".", "..", "./a", "../a", "a/.", "a/..", "a/./b", "a/../b",
            "-a", "a/-b", "-a/b", "a/-b/c", "-",
        ]);
    });
}

#[test]
fn c1_rejects_a_malformed_last_segment() {
    bounded(|| {
        assert_invalid_model(&[
            ":",
            ":tag",
            "name:",
            "a/:tag",
            "a/name:",
            "a:b:c",
            "a/b:c:d",
            "name::tag",
        ]);
    });
}

#[test]
fn c1_rejects_input_with_nothing_left_after_stripping() {
    bounded(|| {
        assert_invalid_model(&[
            "library/",
            "registry.ollama.ai/",
            "registry.ollama.ai/library/",
            "library/library/",
            "LIBRARY/",
        ]);
    });
}

#[test]
fn c1_equivalent_spellings_are_one_key() {
    bounded(|| {
        let spellings = [
            "llama3",
            "LLama3",
            "llama3:latest",
            "library/llama3",
            "registry.ollama.ai/library/llama3:LATEST",
        ];
        let keys: BTreeSet<ModelKey> = spellings.iter().map(|s| parsed(s)).collect();
        assert_eq!(keys.len(), 1);
        assert_ne!(parsed("llama3"), parsed("llama3:8b"));
        assert_ne!(parsed("llama3"), parsed("team/llama3"));
    });
}

#[test]
fn c1_display_is_the_canonical_key() {
    bounded(|| {
        let key = parsed("Registry.Ollama.AI/Library/Llama3");
        assert_eq!(key.to_string(), "llama3:latest");
        assert_eq!(format!("{key}"), key.as_str());
    });
}

#[test]
fn c1_property_valid_names_canonicalise_as_specified() {
    check(generated_name(), |name| {
        let key = ModelKey::parse(&name.input);
        prop_assert!(key.is_ok(), "{:?} gave {:?}", name.input, key);
        if let Ok(key) = key {
            prop_assert_eq!(key.as_str(), name.canonical.as_str());
            prop_assert_eq!(key.to_string(), name.canonical);
        }
        Ok(())
    });
}

#[test]
fn c1_property_parsing_a_canonical_key_returns_it_unchanged() {
    check(generated_name(), |name| {
        let first = parsed(&name.input);
        let second = ModelKey::parse(first.as_str());
        prop_assert!(second.is_ok(), "{:?} gave {:?}", first.as_str(), second);
        if let Ok(second) = second {
            prop_assert_eq!(second.as_str(), first.as_str());
            prop_assert_eq!(second, first);
        }
        Ok(())
    });
}

#[test]
fn c1_property_arbitrary_input_is_rejected_or_canonical() {
    check(hostile_input(), |input| {
        match ModelKey::parse(&input) {
            Err(error) => {
                prop_assert!(
                    matches!(error, LifecycleError::InvalidModel(_)),
                    "{error:?}"
                );
            }
            Ok(key) => {
                let text = key.as_str();
                prop_assert!(!input.is_empty() && input.len() <= 255);
                prop_assert!(text
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "._:/-".contains(c)));
                prop_assert!(!text.starts_with("library/"));
                prop_assert!(!text.starts_with("registry.ollama.ai/"));
                let segments: Vec<&str> = text.split('/').collect();
                prop_assert!(segments
                    .iter()
                    .all(|s| !s.is_empty() && *s != "." && *s != ".." && !s.starts_with('-')));
                let last = segments.last().copied().unwrap_or_default();
                let parts: Vec<&str> = last.split(':').collect();
                prop_assert_eq!(parts.len(), 2);
                prop_assert!(parts.iter().all(|part| !part.is_empty()));
                prop_assert!(segments
                    .iter()
                    .take(segments.len() - 1)
                    .skip(1)
                    .all(|s| !s.contains(':')));
                if text.len() <= 255 {
                    prop_assert_eq!(parsed(text), key.clone());
                }
            }
        }
        Ok(())
    });
}

#[test]
fn c1_property_any_forbidden_character_is_rejected() {
    let forbidden = any::<char>().prop_filter("allowed character", |c| {
        !(c.is_ascii_alphanumeric() || "._:/-".contains(*c))
    });
    check(
        ("[a-z0-9]{0,8}", forbidden, "[a-z0-9]{0,8}"),
        |(head, bad, tail)| {
            let input = format!("{head}{bad}{tail}");
            let result = ModelKey::parse(&input);
            prop_assert!(
                matches!(result, Err(LifecycleError::InvalidModel(_))),
                "{:?} gave {:?}",
                input,
                result
            );
            Ok(())
        },
    );
}

#[test]
fn c1_accepts_everything_the_rules_do_not_reject() {
    bounded(|| {
        assert_parses(&[
            ("a/.x", "a/.x:latest"),
            ("a/...", "a/...:latest"),
            (".hidden/x", ".hidden/x:latest"),
            ("_a/b_:_c", "_a/b_:_c"),
            ("a-/b-:c-", "a-/b-:c-"),
            ("a./b.", "a./b.:latest"),
            ("123", "123:latest"),
            ("a/b/c/d/e/f", "a/b/c/d/e/f:latest"),
            ("localhost:5000", "localhost:5000"),
            (
                "registry.ollama.ai:443/x",
                "registry.ollama.ai:443/x:latest",
            ),
        ]);
    });
}

#[test]
fn c1_rejects_bad_segments_behind_a_stripped_prefix() {
    bounded(|| {
        assert_invalid_model(&[
            "library//x",
            "library/-x",
            "library/..",
            "library/./x",
            "registry.ollama.ai//x",
            "library/x/",
            "library/:tag",
            "library/x:",
            "library/a/b:1/c",
        ]);
    });
}

#[derive(Debug, PartialEq, Eq)]
enum Reference {
    Rejected,
    Canonical(String),
    Unspecified,
}

fn reference_parse(input: &str) -> Reference {
    let allowed = |c: char| c.is_ascii_alphanumeric() || "._:/-".contains(c);
    if input.is_empty() || input.len() > 255 || !input.chars().all(allowed) {
        return Reference::Rejected;
    }
    let lower = input.to_ascii_lowercase();
    let mut rest = lower.as_str();
    while let Some(shorter) = rest
        .strip_prefix("registry.ollama.ai/")
        .or_else(|| rest.strip_prefix("library/"))
    {
        rest = shorter;
    }
    if rest.is_empty() {
        return Reference::Rejected;
    }
    let segments: Vec<&str> = rest.split('/').collect();
    if segments
        .iter()
        .any(|s| s.is_empty() || *s == "." || *s == ".." || s.starts_with('-'))
    {
        return Reference::Rejected;
    }
    let Some((last, earlier)) = segments.split_last() else {
        return Reference::Rejected;
    };
    let parts: Vec<&str> = last.split(':').collect();
    if parts.len() > 2 || parts.iter().any(|part| part.is_empty()) {
        return Reference::Rejected;
    }
    if earlier.iter().skip(1).any(|s| s.contains(':')) {
        return Reference::Rejected;
    }
    if let Some(first) = earlier.first().filter(|s| s.contains(':')) {
        let pieces: Vec<&str> = first.split(':').collect();
        if rest.len() != lower.len() || pieces.len() != 2 || pieces.iter().any(|p| p.is_empty()) {
            return Reference::Unspecified;
        }
    }
    if parts.len() == 2 && (matches!(parts[0], "." | "..") || parts[1].starts_with('-')) {
        return Reference::Unspecified;
    }
    let canonical = if parts.len() == 1 {
        format!("{rest}:latest")
    } else {
        rest.to_string()
    };
    if canonical.len() > 255 {
        return Reference::Unspecified;
    }
    Reference::Canonical(canonical)
}

fn oracle_input() -> impl Strategy<Value = String> {
    prop_oneof![
        hostile_input(),
        "(library/|registry\\.ollama\\.ai/|Library/){0,3}([aB1_.-]{1,4}(:[0-9]{1,3})?/){0,3}[aB1_.-]{0,4}(:[aB1_.-]{0,4}){0,2}",
        "[a-z]{240,260}",
    ]
}

#[test]
fn c1_property_agrees_with_a_reference_parser() {
    bounded(|| {
        let mut runner = TestRunner::new(ProptestConfig {
            cases: 2048,
            max_shrink_iters: 256,
            failure_persistence: None,
            ..ProptestConfig::default()
        });
        let outcome = runner.run(&oracle_input(), |input| {
            let expected = reference_parse(&input);
            if expected == Reference::Unspecified {
                return Ok(());
            }
            let actual = match ModelKey::parse(&input) {
                Ok(key) => Reference::Canonical(key.as_str().to_string()),
                Err(LifecycleError::InvalidModel(_)) => Reference::Rejected,
                Err(error) => return Err(TestCaseError::fail(format!("{input:?}: {error:?}"))),
            };
            prop_assert_eq!(actual, expected, "input {:?}", input);
            Ok(())
        });
        if let Err(error) = outcome {
            panic!("{error}");
        }
    });
}

#[test]
fn c2_golden_names_keep_hash_padding_and_every_replaced_character() {
    bounded(|| {
        let truncated_on_a_replaced_character = format!("{}.b:c", "a".repeat(39));
        let golden = [
            (
                "m137:latest",
                "nanna-model-m137-latest-0038124ff5852f106fb063256c512936".to_string(),
            ),
            (
                truncated_on_a_replaced_character.as_str(),
                format!(
                    "nanna-model-{}--183faeabfaa3df8f9b5f433c73c1b51d",
                    "a".repeat(39)
                ),
            ),
            (
                "a._-b:c",
                "nanna-model-a---b-c-b4ec5fb9064ff78da8c79a04947c228f".to_string(),
            ),
            (
                "_x_:latest",
                "nanna-model--x--latest-7c1a58b07bb1ba127d7ead50eaa59ccc".to_string(),
            ),
        ];
        for (key, name) in golden {
            assert_eq!(expected_container_name(key), name);
            assert_eq!(parsed(key).container_name(), name, "key {key}");
        }
    });
}

#[test]
fn c2_golden_container_names() {
    bounded(|| {
        let golden = [
            ("a:latest", "nanna-model-a-latest-786d2c936e659b4f027da92adc94ea61".to_string()),
            (
                "llama3:latest",
                "nanna-model-llama3-latest-e492b8ebfc957d3bed0cc375e3d7222c".to_string(),
            ),
            (
                "qwen2.5:0.5b",
                "nanna-model-qwen2-5-0-5b-65f8fe0d575cbfcd07f4edb8be1a7df4".to_string(),
            ),
            (
                "localhost:5000/team/model:q4_k_m",
                "nanna-model-localhost-5000-team-model-q4-k-m-618ff95c8fd70af383a3fa1c293ea2ae"
                    .to_string(),
            ),
            (
                "hf.co/bartowski/llama-3.2-1b-instruct-gguf:q4_k_m",
                "nanna-model-hf-co-bartowski-llama-3-2-1b-instruct-gg-09ca8e79ad2dd8d7545af2c219d28e1c"
                    .to_string(),
            ),
        ];
        assert_eq!(fnv1a_128(b""), 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d);
        assert_eq!(fnv1a_128(b"a"), 0xd228_cb69_6f1a_8caf_7891_2b70_4e4a_8964);
        for (key, name) in golden {
            assert_eq!(expected_container_name(key), name);
            assert_eq!(parsed(key).container_name(), name, "key {key}");
        }
    });
}

#[test]
fn c2_name_is_computed_from_the_canonical_key() {
    bounded(|| {
        let name = parsed("Registry.Ollama.AI/library/LLAMA3").container_name();
        assert_eq!(
            name,
            "nanna-model-llama3-latest-e492b8ebfc957d3bed0cc375e3d7222c"
        );
    });
}

#[test]
fn c2_keys_differing_only_after_truncation_get_different_names() {
    bounded(|| {
        let stem = "a".repeat(40);
        let first = parsed(&format!("{stem}one")).container_name();
        let second = parsed(&format!("{stem}two")).container_name();
        let prefix = format!("nanna-model-{stem}-");
        assert!(first.starts_with(&prefix), "{first}");
        assert!(second.starts_with(&prefix), "{second}");
        assert_eq!(first.len(), prefix.len() + 32);
        assert_eq!(second.len(), prefix.len() + 32);
        assert_ne!(first, second);
    });
}

#[test]
fn c2_keys_differing_only_in_replaced_characters_get_different_names() {
    bounded(|| {
        let keys = ["a.b:c", "a-b:c", "a_b:c", "a/b:c", "a.b-c:d", "a:b-c"];
        let names: BTreeSet<String> = keys.iter().map(|k| parsed(k).container_name()).collect();
        assert_eq!(names.len(), keys.len());
        for key in keys {
            assert_eq!(parsed(key).container_name(), expected_container_name(key));
        }
    });
}

#[test]
fn c2_property_names_match_the_independent_computation() {
    check(generated_name(), |name| {
        let actual = parsed(&name.input).container_name();
        prop_assert_eq!(&actual, &expected_container_name(&name.canonical));
        prop_assert!(actual.len() <= "nanna-model-".len() + 40 + 1 + 32);
        prop_assert!(actual
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'));
        Ok(())
    });
}

#[test]
fn c2_property_distinct_keys_get_distinct_names() {
    check((generated_name(), generated_name()), |(left, right)| {
        let first = parsed(&left.input);
        let second = parsed(&right.input);
        prop_assert_eq!(
            first == second,
            first.container_name() == second.container_name()
        );
        Ok(())
    });
}

fn chmod(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).expect("set permissions");
}

fn mode_of(path: &Path) -> u32 {
    fs::symlink_metadata(path).expect("metadata").mode() & 0o777
}

fn make_dir(path: &Path, mode: u32) {
    fs::create_dir(path).expect("create directory");
    chmod(path, mode);
}

fn tempdir() -> TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    chmod(dir.path(), 0o700);
    dir
}

fn private_domain() -> (TempDir, LockDomain) {
    let dir = tempdir();
    let domain = LockDomain::open(dir.path()).expect("open a private lock directory");
    (dir, domain)
}

fn volume(name: &str, target: &str, read_only: bool) -> NamedVolume {
    NamedVolume {
        name: name.to_string(),
        target: target.to_string(),
        read_only,
    }
}

fn base_spec() -> ModelSpec {
    ModelSpec {
        model: parsed("llama3"),
        image: "docker.io/ollama/ollama:0.5.0".to_string(),
        command: vec!["ollama".to_string(), "serve".to_string()],
        port: 11999,
        env: BTreeMap::from([
            ("OLLAMA_HOST".to_string(), "0.0.0.0:11999".to_string()),
            ("OLLAMA_NOPRUNE".to_string(), "1".to_string()),
        ]),
        volumes: vec![
            volume("weights", "/root/.ollama", false),
            volume("extra.data-1_x", "/srv/extra", true),
        ],
        devices: vec!["nvidia.com/gpu=all".to_string(), "/dev/dri".to_string()],
    }
}

fn plan(domain: &LockDomain, spec: &ModelSpec, config: &LifecycleConfig) -> Launch {
    Launch::plan(domain, spec, config).expect("a valid spec and config plan")
}

fn assert_accepted(label: &str, mutate: impl Fn(&mut ModelSpec)) {
    let (_dir, domain) = private_domain();
    let mut spec = base_spec();
    mutate(&mut spec);
    let result = Launch::plan(&domain, &spec, &LifecycleConfig::default());
    assert!(result.is_ok(), "{label}: {result:?}");
}

fn assert_invalid_spec(label: &str, mutate: impl Fn(&mut ModelSpec)) {
    let (_dir, domain) = private_domain();
    let mut spec = base_spec();
    mutate(&mut spec);
    let result = Launch::plan(&domain, &spec, &LifecycleConfig::default());
    assert!(
        matches!(result, Err(LifecycleError::InvalidSpec(_))),
        "{label}: {result:?}"
    );
}

#[test]
fn c3_accepts_a_valid_spec_and_minimal_spec() {
    bounded(|| {
        assert_accepted("base", |_| {});
        assert_accepted("minimal", |spec| {
            spec.command = vec!["sleep".to_string()];
            spec.port = 1;
            spec.env.clear();
            spec.volumes.clear();
            spec.devices.clear();
        });
        assert_accepted("highest port", |spec| spec.port = u16::MAX);
        assert_accepted("empty later argument", |spec| {
            spec.command = vec!["server".to_string(), String::new()];
        });
        assert_accepted("empty env value", |spec| {
            spec.env.insert("EMPTY".to_string(), String::new());
        });
        assert_accepted("equals sign in env value", |spec| {
            spec.env.insert("PAIR".to_string(), "a=b".to_string());
        });
    });
}

#[test]
fn c3_rejects_an_empty_or_dashed_image() {
    bounded(|| {
        for image in ["", "-", "-alpine", "--privileged"] {
            assert_invalid_spec(image, |spec| spec.image = image.to_string());
        }
    });
}

#[test]
fn c3_rejects_an_empty_command_or_first_argument() {
    bounded(|| {
        assert_invalid_spec("no command", |spec| spec.command.clear());
        assert_invalid_spec("empty argv0", |spec| spec.command = vec![String::new()]);
        assert_invalid_spec("empty argv0 with arguments", |spec| {
            spec.command = vec![String::new(), "serve".to_string()];
        });
    });
}

#[test]
fn c3_rejects_port_zero() {
    bounded(|| assert_invalid_spec("port 0", |spec| spec.port = 0));
}

#[test]
fn c3_checks_env_entries_that_sort_after_valid_ones() {
    bounded(|| {
        for name in ["z=", "z=z", "ZZ\0", "z\0z"] {
            assert_invalid_spec(name, |spec| {
                spec.env.insert(name.to_string(), "v".to_string());
            });
        }
        assert_invalid_spec("value of the last entry", |spec| {
            spec.env.insert("zzz".to_string(), "a\0b".to_string());
        });
        assert_invalid_spec("entry between valid ones", |spec| {
            spec.env = BTreeMap::from([
                ("A".to_string(), "1".to_string()),
                ("M".to_string(), "\0".to_string()),
                ("Z".to_string(), "1".to_string()),
            ]);
        });
    });
}

#[test]
fn c3_accepts_everything_the_rules_do_not_reject() {
    bounded(|| {
        for name in ["lower", "1X", "a.b", "-x", "with space"] {
            assert_accepted(name, |spec| {
                spec.env.insert(name.to_string(), "v".to_string());
            });
        }
        for value in ["line\nbreak", "-dashed", "with space", "a,b:c"] {
            assert_accepted(value, |spec| {
                spec.env.insert("NAME".to_string(), value.to_string());
            });
        }
        assert_accepted("dashes inside the image", |spec| {
            spec.image = "ghcr.io/some-org/some-server:1.0-rc1".to_string();
        });
        assert_accepted("dashed later arguments", |spec| {
            spec.command = ["server", "--port", "1", "-v", "--"]
                .map(String::from)
                .to_vec();
        });
        assert_accepted("dashes inside a device", |spec| {
            spec.devices = vec!["/dev/dri/by-path/card-0".to_string()];
        });
        for target in ["/data dir", "/-dashed", "/data/", "/a=b"] {
            assert_accepted(target, |spec| {
                spec.volumes = vec![volume("weights", target, false)];
            });
        }
    });
}

#[test]
fn c3_rejects_reserved_targets_on_read_only_and_later_volumes() {
    bounded(|| {
        for target in ["/", "/run/nanna", "/run/nanna/beat", "/a:b", "/a,b"] {
            assert_invalid_spec(target, |spec| {
                spec.volumes = vec![volume("weights", target, true)];
            });
            assert_invalid_spec(target, |spec| {
                spec.volumes.push(volume("later", target, false));
            });
        }
        assert_invalid_spec("empty later device", |spec| {
            spec.devices.push(String::new());
        });
    });
}

#[test]
fn c3_rejects_bad_env_names_and_values() {
    bounded(|| {
        for name in ["", "=", "A=B", "=A", "A=", "A\0B", "\0"] {
            assert_invalid_spec(name, |spec| {
                spec.env.insert(name.to_string(), "v".to_string());
            });
        }
        for value in ["\0", "a\0b", "tail\0"] {
            assert_invalid_spec(value, |spec| {
                spec.env.insert("NAME".to_string(), value.to_string());
            });
        }
    });
}

#[test]
fn c3_accepts_well_formed_volume_names() {
    bounded(|| {
        for name in ["a", "A", "0", "weights", "A.b_c-d", "v..", "9-_."] {
            assert_accepted(name, |spec| {
                spec.volumes = vec![volume(name, "/data", false)];
            });
        }
    });
}

#[test]
fn c3_rejects_volume_names_that_could_be_host_paths() {
    bounded(|| {
        for name in [
            "",
            "/",
            "/host",
            "/run/podman/podman.sock",
            "./relative",
            "../up",
            ".hidden",
            "-flag",
            "_under",
            "a/b",
            "a:b",
            "a,b",
            "a b",
            "a\0b",
            "~home",
            "v\u{e9}",
            "\u{e9}v",
            "name\n",
        ] {
            assert_invalid_spec(name, |spec| {
                spec.volumes = vec![volume(name, "/data", false)];
            });
        }
    });
}

#[test]
fn c3_rejects_bad_volume_targets() {
    bounded(|| {
        for target in [
            "",
            "data",
            "./data",
            "../data",
            "/",
            "/data:ro",
            "/data:Z",
            "/a:b/c",
            "/data,z",
            "/a,b/c",
            "/run/nanna",
            "/run/nanna/",
            "/run/nanna/beat",
            "/run/nanna/deep/er",
        ] {
            assert_invalid_spec(target, |spec| {
                spec.volumes = vec![volume("weights", target, false)];
            });
        }
    });
}

#[test]
fn c3_accepts_targets_beside_the_state_directory() {
    bounded(|| {
        for target in [
            "/data",
            "/run",
            "/run/nannax",
            "/run/nanna-data",
            "/run/other",
            "/srv/run/nanna",
            "/root/.ollama",
        ] {
            assert_accepted(target, |spec| {
                spec.volumes = vec![volume("weights", target, false)];
            });
        }
    });
}

#[test]
fn c3_checks_every_volume_and_device_not_only_the_first() {
    bounded(|| {
        assert_invalid_spec("second volume name", |spec| {
            spec.volumes.push(volume("/etc", "/etc-copy", true));
        });
        assert_invalid_spec("second volume target", |spec| {
            spec.volumes.push(volume("ok", "relative", true));
        });
        assert_invalid_spec("later device", |spec| {
            spec.devices.push("--privileged".to_string());
        });
    });
}

#[test]
fn c3_rejects_empty_or_dashed_devices() {
    bounded(|| {
        for device in ["", "-", "-v", "--privileged"] {
            assert_invalid_spec(device, |spec| spec.devices = vec![device.to_string()]);
        }
    });
}

#[test]
fn c3_rejects_an_invalid_config_as_invalid_config() {
    bounded(|| {
        let (_dir, domain) = private_domain();
        for (label, config) in invalid_configs() {
            let result = Launch::plan(&domain, &base_spec(), &config);
            assert!(
                matches!(result, Err(LifecycleError::InvalidConfig(_))),
                "{label}: {result:?}"
            );
        }
    });
}

#[test]
fn c3_property_dashed_images_and_devices_and_nul_env_are_rejected() {
    check(
        ("-[ -~]{0,20}", "[ -~]{0,8}", "[ -~]{0,8}"),
        |(dashed, head, tail)| {
            let (_dir, domain) = private_domain();
            let config = LifecycleConfig::default();
            let mut image = base_spec();
            image.image = dashed.clone();
            let mut device = base_spec();
            device.devices.push(dashed);
            let mut value = base_spec();
            value
                .env
                .insert("NAME".to_string(), format!("{head}\0{tail}"));
            for spec in [image, device, value] {
                let result = Launch::plan(&domain, &spec, &config);
                prop_assert!(
                    matches!(result, Err(LifecycleError::InvalidSpec(_))),
                    "{:?}",
                    result
                );
            }
            Ok(())
        },
    );
}

#[test]
fn c3_property_volume_names_follow_the_pattern() {
    check("[A-Za-z0-9_./:, -]{0,12}", |name| {
        let (_dir, domain) = private_domain();
        let mut spec = base_spec();
        spec.volumes = vec![volume(&name, "/data", false)];
        let bytes = name.as_bytes();
        let valid = bytes.first().is_some_and(u8::is_ascii_alphanumeric)
            && bytes
                .iter()
                .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(b));
        let result = Launch::plan(&domain, &spec, &LifecycleConfig::default());
        if valid {
            prop_assert!(result.is_ok(), "{:?} gave {:?}", name, result);
        } else {
            prop_assert!(
                matches!(result, Err(LifecycleError::InvalidSpec(_))),
                "{:?} gave {:?}",
                name,
                result
            );
        }
        Ok(())
    });
}

fn spec_hash(launch: &Launch) -> String {
    launch
        .labels
        .get(SPEC_LABEL)
        .cloned()
        .expect("spec label is set")
}

fn sorted_volumes(volumes: &[NamedVolume]) -> Vec<(String, String, bool)> {
    let mut sorted: Vec<_> = volumes
        .iter()
        .map(|v| (v.name.clone(), v.target.clone(), v.read_only))
        .collect();
    sorted.sort();
    sorted
}

fn sorted(values: &[String]) -> Vec<String> {
    let mut sorted = values.to_vec();
    sorted.sort();
    sorted
}

#[test]
fn c4_sets_the_name_and_copies_the_spec_and_bounds() {
    bounded(|| {
        let (_dir, domain) = private_domain();
        let spec = base_spec();
        let config = LifecycleConfig {
            heartbeat_ttl: Duration::from_secs(77),
            heartbeat_interval: Duration::from_secs(7),
            stop_grace: Duration::from_secs(3),
            ..LifecycleConfig::default()
        };
        let launch = plan(&domain, &spec, &config);
        assert_eq!(launch.name, spec.model.container_name());
        assert_eq!(
            launch.name,
            "nanna-model-llama3-latest-e492b8ebfc957d3bed0cc375e3d7222c"
        );
        assert_eq!(launch.image, spec.image);
        assert_eq!(launch.command, spec.command);
        assert_eq!(launch.port, spec.port);
        assert_eq!(launch.env, spec.env);
        assert_eq!(
            sorted_volumes(&launch.volumes),
            sorted_volumes(&spec.volumes)
        );
        assert_eq!(sorted(&launch.devices), sorted(&spec.devices));
        assert_eq!(launch.heartbeat_ttl, Duration::from_secs(77));
        assert_eq!(launch.stop_grace, Duration::from_secs(3));
    });
}

#[test]
fn c4_sets_exactly_four_labels() {
    bounded(|| {
        let (_dir, domain) = private_domain();
        let launch = plan(&domain, &base_spec(), &LifecycleConfig::default());
        assert_eq!(MANAGED_LABEL, "nanna.model-lifecycle.managed");
        assert_eq!(DOMAIN_LABEL, "nanna.model-lifecycle.domain");
        assert_eq!(MODEL_LABEL, "nanna.model-lifecycle.model");
        assert_eq!(SPEC_LABEL, "nanna.model-lifecycle.spec");
        let keys: BTreeSet<&str> = launch.labels.keys().map(String::as_str).collect();
        assert_eq!(
            keys,
            BTreeSet::from([MANAGED_LABEL, DOMAIN_LABEL, MODEL_LABEL, SPEC_LABEL])
        );
        assert_eq!(
            launch.labels.get(MANAGED_LABEL).map(String::as_str),
            Some("1")
        );
        assert_eq!(
            launch.labels.get(DOMAIN_LABEL).map(String::as_str),
            domain.dir().to_str()
        );
        assert_eq!(
            launch.labels.get(MODEL_LABEL).map(String::as_str),
            Some("llama3:latest")
        );
        let hash = spec_hash(&launch);
        assert_eq!(hash.len(), 16, "{hash}");
        assert!(hash.chars().all(|c| c.is_ascii_hexdigit()), "{hash}");
    });
}

#[test]
fn c4_domain_label_follows_the_lock_directory() {
    bounded(|| {
        let (_first_dir, first) = private_domain();
        let (_second_dir, second) = private_domain();
        let config = LifecycleConfig::default();
        let one = plan(&first, &base_spec(), &config);
        let two = plan(&second, &base_spec(), &config);
        assert_eq!(
            one.labels.get(DOMAIN_LABEL).map(String::as_str),
            first.dir().to_str()
        );
        assert_eq!(
            two.labels.get(DOMAIN_LABEL).map(String::as_str),
            second.dir().to_str()
        );
        assert_ne!(one.labels.get(DOMAIN_LABEL), two.labels.get(DOMAIN_LABEL));
        assert_eq!(one.name, two.name);
    });
}

#[test]
fn c4_spec_hash_is_stable_for_equal_input() {
    bounded(|| {
        let (_dir, domain) = private_domain();
        let config = LifecycleConfig::default();
        let first = plan(&domain, &base_spec(), &config);
        let second = plan(&domain, &base_spec(), &config.clone());
        assert_eq!(first, second);
        assert_eq!(spec_hash(&first), spec_hash(&second));
    });
}

#[test]
fn c4_spec_hash_ignores_volume_and_device_order() {
    bounded(|| {
        let (_dir, domain) = private_domain();
        let config = LifecycleConfig::default();
        let mut spec = base_spec();
        spec.volumes.push(volume("third", "/third", false));
        spec.devices.push("/dev/kfd".to_string());
        let original = spec_hash(&plan(&domain, &spec, &config));
        for rotation in 0..3 {
            let mut shuffled = spec.clone();
            shuffled.volumes.rotate_left(rotation);
            shuffled.devices.reverse();
            shuffled.devices.rotate_left(rotation);
            assert_eq!(spec_hash(&plan(&domain, &shuffled, &config)), original);
        }
    });
}

#[test]
fn c4_spec_hash_changes_with_every_listed_input() {
    bounded(|| {
        let (_dir, domain) = private_domain();
        let config = LifecycleConfig::default();
        let original = spec_hash(&plan(&domain, &base_spec(), &config));
        type Mutation = (&'static str, fn(&mut ModelSpec));
        let mutations: [Mutation; 18] = [
            ("image", |s| s.image.push_str("-rc1")),
            ("command argument", |s| s.command.push("--verbose".into())),
            ("command program", |s| s.command[0] = "llama-server".into()),
            ("command order", |s| s.command.reverse()),
            ("command split", |s| {
                s.command = vec!["ollamas".into(), "erve".into()];
            }),
            ("port", |s| s.port += 1),
            ("env value", |s| {
                s.env.insert("OLLAMA_NOPRUNE".into(), "0".into());
            }),
            ("env added", |s| {
                s.env.insert("MORE".into(), "1".into());
            }),
            ("env removed", |s| {
                s.env.remove("OLLAMA_NOPRUNE");
            }),
            ("env name", |s| {
                s.env.remove("OLLAMA_NOPRUNE");
                s.env.insert("OLLAMA_PRUNE".into(), "1".into());
            }),
            ("volume name", |s| s.volumes[0].name = "weights2".into()),
            ("volume target", |s| s.volumes[0].target = "/models".into()),
            ("volume mode", |s| s.volumes[0].read_only = true),
            ("volume added", |s| {
                s.volumes.push(NamedVolume {
                    name: "added".into(),
                    target: "/added".into(),
                    read_only: false,
                });
            }),
            ("volume removed", |s| {
                s.volumes.pop();
            }),
            ("device value", |s| s.devices[0] = "/dev/kfd".into()),
            ("device added", |s| s.devices.push("/dev/kfd".into())),
            ("device removed", |s| {
                s.devices.pop();
            }),
        ];
        let mut seen = BTreeMap::from([(original.clone(), "original")]);
        for (label, mutate) in mutations {
            let mut spec = base_spec();
            mutate(&mut spec);
            let hash = spec_hash(&plan(&domain, &spec, &config));
            assert_ne!(hash, original, "{label} did not change the spec hash");
            if let Some(other) = seen.insert(hash, label) {
                panic!("{label} and {other} share a spec hash");
            }
        }
    });
}

fn words(list: &[&str]) -> Vec<String> {
    list.iter().map(|word| word.to_string()).collect()
}

fn env_of(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(name, value)| (name.to_string(), value.to_string()))
        .collect()
}

#[test]
fn c4_spec_hash_keeps_field_boundaries_and_pairings() {
    bounded(|| {
        let (_dir, domain) = private_domain();
        let config = LifecycleConfig::default();
        let hash = |mutate: &dyn Fn(&mut ModelSpec)| {
            let mut spec = base_spec();
            mutate(&mut spec);
            spec_hash(&plan(&domain, &spec, &config))
        };
        let differ = |label: &str, left: String, right: String| {
            assert_ne!(left, right, "{label} share a spec hash");
        };
        differ(
            "env name and value boundary",
            hash(&|s| s.env = env_of(&[("A", "BC")])),
            hash(&|s| s.env = env_of(&[("AB", "C")])),
        );
        differ(
            "env entry boundary",
            hash(&|s| s.env = env_of(&[("A", "1B2")])),
            hash(&|s| s.env = env_of(&[("A", "1"), ("B", "2")])),
        );
        differ(
            "env values swapped between names",
            hash(&|s| s.env = env_of(&[("A", "1"), ("B", "2")])),
            hash(&|s| s.env = env_of(&[("A", "2"), ("B", "1")])),
        );
        differ(
            "command argument boundary",
            hash(&|s| s.command = words(&["ab", "c"])),
            hash(&|s| s.command = words(&["a", "bc"])),
        );
        differ(
            "image and command boundary",
            hash(&|s| {
                s.image = "ab".to_string();
                s.command = words(&["c"]);
            }),
            hash(&|s| {
                s.image = "a".to_string();
                s.command = words(&["bc"]);
            }),
        );
        differ(
            "device boundary",
            hash(&|s| s.devices = words(&["/dev/a/dev/b"])),
            hash(&|s| s.devices = words(&["/dev/a", "/dev/b"])),
        );
        differ(
            "command and device boundary",
            hash(&|s| {
                s.command = words(&["x", "/dev/a"]);
                s.devices.clear();
            }),
            hash(&|s| {
                s.command = words(&["x"]);
                s.devices = words(&["/dev/a"]);
            }),
        );
        differ(
            "repeated devices that cancel out",
            hash(&|s| s.devices = words(&["/dev/a", "/dev/a", "/dev/b"])),
            hash(&|s| s.devices = words(&["/dev/b"])),
        );
        differ(
            "read-only flags swapped between volumes",
            hash(&|s| s.volumes = vec![volume("a", "/a", true), volume("b", "/b", false)]),
            hash(&|s| s.volumes = vec![volume("a", "/a", false), volume("b", "/b", true)]),
        );
        differ(
            "targets swapped between volumes",
            hash(&|s| s.volumes = vec![volume("a", "/a", false), volume("b", "/b", false)]),
            hash(&|s| s.volumes = vec![volume("a", "/b", false), volume("b", "/a", false)]),
        );
        let bounds = |ttl: u64, grace: u64| {
            let config = LifecycleConfig {
                heartbeat_ttl: Duration::from_secs(ttl),
                heartbeat_interval: Duration::from_millis(100),
                stop_grace: Duration::from_secs(grace),
                ..LifecycleConfig::default()
            };
            spec_hash(&plan(&domain, &base_spec(), &config))
        };
        differ("ttl and grace boundary", bounds(12, 3), bounds(1, 23));
    });
}

const HASH_CHILD_DOMAIN: &str = "NANNA_IDENTITY_HASH_CHILD_DOMAIN";
const HASH_MARKER: &str = "spec-hash=<";

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn hash_in_child_process(dir: &Path) -> String {
    let output = dir.join("child-output");
    let log = fs::File::create(&output).expect("create child output");
    let child = Command::new(std::env::current_exe().expect("current executable"))
        .args([
            "--exact",
            "c4_spec_hash_is_stable_across_processes",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(HASH_CHILD_DOMAIN, dir)
        .stdin(Stdio::null())
        .stdout(log.try_clone().expect("clone child output"))
        .stderr(log)
        .spawn()
        .expect("spawn child test process");
    let mut child = ChildGuard(child);
    let deadline = Instant::now() + DEADLINE / 2;
    let status = loop {
        if let Some(status) = child.0.try_wait().expect("poll child") {
            break status;
        }
        assert!(Instant::now() < deadline, "child test process hung");
        std::thread::sleep(Duration::from_millis(20));
    };
    let text = fs::read_to_string(&output).expect("read child output");
    assert!(status.success(), "child failed: {text}");
    text.split_once(HASH_MARKER)
        .and_then(|(_, rest)| rest.split_once('>'))
        .map(|(hash, _)| hash.to_string())
        .unwrap_or_else(|| panic!("child printed no hash: {text}"))
}

#[test]
fn c4_spec_hash_is_stable_across_processes() {
    bounded(|| {
        if let Some(dir) = std::env::var_os(HASH_CHILD_DOMAIN) {
            let domain = LockDomain::open(Path::new(&dir)).expect("child opens the domain");
            let launch = plan(&domain, &base_spec(), &LifecycleConfig::default());
            println!("{HASH_MARKER}{}>", spec_hash(&launch));
            return;
        }
        let (dir, domain) = private_domain();
        let launch = plan(&domain, &base_spec(), &LifecycleConfig::default());
        let here = spec_hash(&launch);
        for _ in 0..2 {
            assert_eq!(hash_in_child_process(dir.path()), here);
        }
    });
}

#[test]
fn c4_spec_hash_changes_with_heartbeat_ttl_and_stop_grace() {
    bounded(|| {
        let (_dir, domain) = private_domain();
        let base = LifecycleConfig::default();
        let original = spec_hash(&plan(&domain, &base_spec(), &base));
        let longer_ttl = LifecycleConfig {
            heartbeat_ttl: base.heartbeat_ttl + Duration::from_secs(1),
            ..base.clone()
        };
        let longer_grace = LifecycleConfig {
            stop_grace: base.stop_grace + Duration::from_secs(1),
            ..base.clone()
        };
        let swapped = LifecycleConfig {
            heartbeat_ttl: Duration::from_secs(10),
            heartbeat_interval: Duration::from_secs(1),
            stop_grace: Duration::from_secs(120),
            ..base.clone()
        };
        let ttl_hash = spec_hash(&plan(&domain, &base_spec(), &longer_ttl));
        let grace_hash = spec_hash(&plan(&domain, &base_spec(), &longer_grace));
        let swapped_hash = spec_hash(&plan(&domain, &base_spec(), &swapped));
        assert_ne!(ttl_hash, original);
        assert_ne!(grace_hash, original);
        assert_ne!(ttl_hash, grace_hash);
        assert_ne!(swapped_hash, original);
    });
}

fn generated_spec() -> impl Strategy<Value = ModelSpec> {
    let command = proptest::collection::vec("[a-z]{1,6}", 1..4);
    let env = proptest::collection::btree_map("[A-Z_]{1,6}", "[ -~]{0,8}", 0..4);
    let volumes = proptest::collection::btree_map("[a-z][a-z0-9]{0,6}", any::<bool>(), 0..5);
    let devices = proptest::collection::btree_set("/dev/[a-z]{1,5}", 0..5);
    ("[a-z]{1,10}", command, 1u16.., env, volumes, devices).prop_map(
        |(image, command, port, env, volumes, devices)| ModelSpec {
            model: parsed("llama3"),
            image,
            command,
            port,
            env,
            volumes: volumes
                .into_iter()
                .map(|(name, read_only)| volume(&name, &format!("/mnt/{name}"), read_only))
                .collect(),
            devices: devices.into_iter().collect(),
        },
    )
}

#[test]
fn c4_property_spec_hash_ignores_order() {
    let reordered = generated_spec().prop_flat_map(|spec| {
        let volumes = Just(spec.volumes.clone()).prop_shuffle();
        let devices = Just(spec.devices.clone()).prop_shuffle();
        (Just(spec), volumes, devices)
    });
    check(reordered, |(spec, volumes, devices)| {
        let (_dir, domain) = private_domain();
        let config = LifecycleConfig::default();
        let mut shuffled = spec.clone();
        shuffled.volumes = volumes;
        shuffled.devices = devices;
        let first = plan(&domain, &spec, &config);
        let second = plan(&domain, &shuffled, &config);
        prop_assert_eq!(spec_hash(&first), spec_hash(&second));
        prop_assert_eq!(first.labels.len(), 4);
        Ok(())
    });
}

#[test]
fn c4_property_different_specs_hash_differently() {
    check((generated_spec(), generated_spec()), |(left, right)| {
        let (_dir, domain) = private_domain();
        let config = LifecycleConfig::default();
        let first = spec_hash(&plan(&domain, &left, &config));
        let second = spec_hash(&plan(&domain, &right, &config));
        prop_assert_eq!(left == right, first == second);
        Ok(())
    });
}

fn with(mutate: impl FnOnce(&mut LifecycleConfig)) -> LifecycleConfig {
    let mut config = LifecycleConfig {
        heartbeat_ttl: Duration::from_secs(120),
        heartbeat_interval: Duration::from_secs(30),
        stop_grace: Duration::from_secs(10),
        startup_timeout: Duration::from_secs(120),
        lock_timeout: Duration::from_secs(300),
        poll_interval: Duration::from_secs(1),
        watchdog_start_timeout: Duration::from_secs(10),
    };
    mutate(&mut config);
    config
}

fn invalid_configs() -> Vec<(&'static str, LifecycleConfig)> {
    vec![
        ("zero ttl", with(|c| c.heartbeat_ttl = Duration::ZERO)),
        (
            "sub-second ttl",
            with(|c| {
                c.heartbeat_ttl = Duration::from_millis(999);
                c.heartbeat_interval = Duration::from_millis(1);
            }),
        ),
        (
            "fractional ttl",
            with(|c| c.heartbeat_ttl = Duration::from_millis(120_500)),
        ),
        (
            "ttl one nanosecond over a second",
            with(|c| c.heartbeat_ttl = Duration::new(120, 1)),
        ),
        (
            "zero interval",
            with(|c| c.heartbeat_interval = Duration::ZERO),
        ),
        (
            "interval just over a quarter",
            with(|c| c.heartbeat_interval = Duration::new(30, 1)),
        ),
        (
            "interval equal to ttl",
            with(|c| c.heartbeat_interval = Duration::from_secs(120)),
        ),
        (
            "interval that overflows when quadrupled",
            with(|c| c.heartbeat_interval = Duration::MAX),
        ),
        (
            "ttl too short for the interval",
            with(|c| c.heartbeat_ttl = Duration::from_secs(119)),
        ),
        (
            "fractional grace",
            with(|c| c.stop_grace = Duration::from_millis(1_500)),
        ),
        (
            "sub-second grace",
            with(|c| c.stop_grace = Duration::from_nanos(1)),
        ),
        (
            "zero startup timeout",
            with(|c| c.startup_timeout = Duration::ZERO),
        ),
        (
            "zero lock timeout",
            with(|c| c.lock_timeout = Duration::ZERO),
        ),
        (
            "zero poll interval",
            with(|c| c.poll_interval = Duration::ZERO),
        ),
        (
            "zero watchdog start timeout",
            with(|c| c.watchdog_start_timeout = Duration::ZERO),
        ),
    ]
}

#[test]
fn c5_default_matches_the_table() {
    bounded(|| {
        assert_eq!(LifecycleConfig::default(), with(|_| {}));
    });
}

#[test]
fn c5_default_is_valid() {
    bounded(|| {
        let result = LifecycleConfig::default().validate();
        assert!(result.is_ok(), "{result:?}");
    });
}

#[test]
fn c5_rejects_every_broken_rule() {
    bounded(|| {
        for (label, config) in invalid_configs() {
            let result = config.validate();
            assert!(
                matches!(result, Err(LifecycleError::InvalidConfig(_))),
                "{label}: {result:?}"
            );
        }
    });
}

#[test]
fn c5_accepts_the_boundaries() {
    bounded(|| {
        let tiny = Duration::from_nanos(1);
        let boundaries = [
            (
                "shortest ttl",
                with(|c| {
                    c.heartbeat_ttl = Duration::from_secs(1);
                    c.heartbeat_interval = Duration::from_millis(250);
                }),
            ),
            (
                "interval exactly a quarter",
                with(|c| c.heartbeat_interval = Duration::from_secs(30)),
            ),
            ("tiny interval", with(|c| c.heartbeat_interval = tiny)),
            (
                "one second grace",
                with(|c| c.stop_grace = Duration::from_secs(1)),
            ),
            ("tiny startup timeout", with(|c| c.startup_timeout = tiny)),
            ("tiny lock timeout", with(|c| c.lock_timeout = tiny)),
            ("tiny poll interval", with(|c| c.poll_interval = tiny)),
            (
                "tiny watchdog start timeout",
                with(|c| c.watchdog_start_timeout = tiny),
            ),
        ];
        for (label, config) in boundaries {
            let result = config.validate();
            assert!(result.is_ok(), "{label}: {result:?}");
        }
    });
}

#[test]
fn c5_accepts_long_durations_because_no_upper_bound_is_specified() {
    bounded(|| {
        let long = Duration::from_secs(1_000_000_000);
        let config = LifecycleConfig {
            heartbeat_ttl: long,
            heartbeat_interval: long / 4,
            stop_grace: long,
            startup_timeout: long,
            lock_timeout: long,
            poll_interval: long,
            watchdog_start_timeout: long,
        };
        let result = config.validate();
        assert!(result.is_ok(), "{result:?}");
    });
}

#[test]
fn c5_property_whole_second_ttl_with_a_short_interval_is_valid() {
    let strategy = (1u64..1_000_000, any::<u64>(), 0u64..10_000);
    check(strategy, |(ttl, pick, grace)| {
        let ttl = Duration::from_secs(ttl);
        let quarter = u64::try_from(ttl.as_nanos() / 4).unwrap_or(u64::MAX);
        let interval = Duration::from_nanos(1 + pick % quarter);
        let config = with(|c| {
            c.heartbeat_ttl = ttl;
            c.heartbeat_interval = interval;
            c.stop_grace = Duration::from_secs(grace.max(1));
        });
        let result = config.validate();
        prop_assert!(result.is_ok(), "{:?} gave {:?}", config, result);
        Ok(())
    });
}

#[test]
fn c5_property_an_interval_above_a_quarter_is_invalid() {
    check((1u64..1_000_000, 1u64..u64::MAX / 2), |(ttl, excess)| {
        let ttl = Duration::from_secs(ttl);
        let config = with(|c| {
            c.heartbeat_ttl = ttl;
            c.heartbeat_interval = ttl / 4 + Duration::from_nanos(excess);
        });
        let result = config.validate();
        prop_assert!(
            matches!(result, Err(LifecycleError::InvalidConfig(_))),
            "{:?} gave {:?}",
            config,
            result
        );
        Ok(())
    });
}

#[test]
fn c5_property_fractional_seconds_are_invalid() {
    check((4u64..1_000_000, 1u32..1_000_000_000), |(secs, nanos)| {
        let ttl = with(|c| {
            c.heartbeat_ttl = Duration::new(secs, nanos);
            c.heartbeat_interval = Duration::from_secs(1);
        });
        let grace = with(|c| c.stop_grace = Duration::new(secs, nanos));
        for config in [ttl, grace] {
            let result = config.validate();
            prop_assert!(
                matches!(result, Err(LifecycleError::InvalidConfig(_))),
                "{:?} gave {:?}",
                config,
                result
            );
        }
        Ok(())
    });
}

fn effective_uid() -> u32 {
    unsafe { libc::geteuid() }
}

struct Host {
    root: TempDir,
    facts: HostFacts,
}

impl Host {
    fn new() -> Self {
        let host = Self::without_user_dir();
        make_dir(&host.user_dir(), 0o700);
        host
    }

    fn without_user_dir() -> Self {
        let root = tempdir();
        let facts = HostFacts {
            euid: effective_uid(),
            runtime_root: root.path().to_path_buf(),
            xdg_runtime_dir: None,
            remote_podman: None,
            containerised: false,
        };
        Self { root, facts }
    }

    fn user_dir(&self) -> PathBuf {
        self.root.path().join(self.facts.euid.to_string())
    }

    fn lock_dir(&self) -> PathBuf {
        self.user_dir().join(LOCK_DIR_NAME)
    }

    fn tree(&self) -> BTreeSet<PathBuf> {
        let mut found = BTreeSet::new();
        let mut pending = vec![self.root.path().to_path_buf()];
        while let Some(dir) = pending.pop() {
            for entry in fs::read_dir(&dir).expect("read directory") {
                let entry = entry.expect("directory entry");
                if entry.file_type().expect("file type").is_dir() {
                    pending.push(entry.path());
                }
                found.insert(entry.path());
            }
        }
        found
    }

    fn assert_refused(&self, expected: fn(&LifecycleError) -> bool) {
        let before = self.tree();
        match LockDomain::resolve(&self.facts) {
            Ok(domain) => panic!("resolved {:?} for {:?}", domain, self.facts),
            Err(error) => assert!(expected(&error), "{error:?} for {:?}", self.facts),
        }
        assert_eq!(self.tree(), before, "a refusal must create nothing");
    }
}

fn is_unsupported(error: &LifecycleError) -> bool {
    matches!(error, LifecycleError::Unsupported(_))
}

fn is_lock_directory(error: &LifecycleError) -> bool {
    matches!(error, LifecycleError::LockDirectory { .. })
}

#[test]
fn c6_resolves_and_creates_a_private_lock_directory() {
    bounded(|| {
        let host = Host::new();
        let domain = LockDomain::resolve(&host.facts).expect("resolve");
        assert_eq!(domain.dir(), host.lock_dir());
        let metadata = fs::symlink_metadata(host.lock_dir()).expect("lock directory exists");
        assert!(metadata.is_dir());
        assert_eq!(metadata.uid(), effective_uid());
        assert_eq!(mode_of(&host.lock_dir()), 0o700);
    });
}

#[test]
fn c6_resolving_again_reuses_the_directory_and_its_files() {
    bounded(|| {
        let host = Host::new();
        let first = LockDomain::resolve(&host.facts).expect("first resolve");
        let kept = host.lock_dir().join("store");
        fs::write(&kept, b"kept").expect("write file");
        let second = LockDomain::resolve(&host.facts).expect("second resolve");
        assert_eq!(first, second);
        assert_eq!(fs::read(&kept).expect("file survives"), b"kept");
        assert_eq!(mode_of(&host.lock_dir()), 0o700);
    });
}

#[test]
fn c6_resolved_directory_can_be_opened() {
    bounded(|| {
        let host = Host::new();
        let resolved = LockDomain::resolve(&host.facts).expect("resolve");
        let opened = LockDomain::open(&host.lock_dir()).expect("open");
        assert_eq!(resolved, opened);
    });
}

#[test]
fn c6_accepts_a_matching_xdg_runtime_dir() {
    bounded(|| {
        let mut host = Host::new();
        host.facts.xdg_runtime_dir = Some(host.user_dir());
        let domain = LockDomain::resolve(&host.facts).expect("resolve");
        assert_eq!(domain.dir(), host.lock_dir());
    });
}

#[test]
fn c6_refuses_containerised_nanna() {
    bounded(|| {
        let mut host = Host::new();
        host.facts.containerised = true;
        host.assert_refused(is_unsupported);
    });
}

#[test]
fn c6_refuses_a_remote_podman() {
    bounded(|| {
        for remote in ["ssh://user@example.invalid/run/podman.sock", "other"] {
            let mut host = Host::new();
            host.facts.remote_podman = Some(remote.to_string());
            host.assert_refused(is_unsupported);
        }
    });
}

#[test]
fn c6_refuses_a_different_xdg_runtime_dir_without_fallback() {
    bounded(|| {
        let mut host = Host::new();
        let other = host.root.path().join("elsewhere");
        make_dir(&other, 0o700);
        let candidates = [
            other,
            host.root.path().to_path_buf(),
            host.user_dir().join("nested"),
            host.root
                .path()
                .join(host.facts.euid.wrapping_add(1).to_string()),
        ];
        for candidate in candidates {
            host.facts.xdg_runtime_dir = Some(candidate);
            host.assert_refused(|error| is_lock_directory(error) || is_unsupported(error));
        }
    });
}

#[test]
fn c6_refuses_a_missing_user_directory_without_creating_it() {
    bounded(|| {
        let host = Host::without_user_dir();
        host.assert_refused(is_lock_directory);
        assert!(!host.user_dir().exists());
    });
}

#[test]
fn c6_refuses_a_missing_runtime_root() {
    bounded(|| {
        let mut host = Host::without_user_dir();
        let absent = host.root.path().join("absent");
        host.facts.runtime_root = absent.clone();
        host.assert_refused(is_lock_directory);
        assert!(!absent.exists());
    });
}

#[test]
fn c6_refuses_a_user_path_that_is_a_file() {
    bounded(|| {
        let host = Host::without_user_dir();
        fs::write(host.user_dir(), b"not a directory").expect("write file");
        host.assert_refused(|_| true);
    });
}

#[test]
fn c6_refuses_a_user_directory_owned_by_someone_else() {
    bounded(|| {
        let mut host = Host::new();
        let real_lock_dir = host.lock_dir();
        host.facts.euid = effective_uid().wrapping_add(1);
        make_dir(&host.user_dir(), 0o700);
        host.assert_refused(is_lock_directory);
        assert!(!host.lock_dir().exists());
        assert!(!real_lock_dir.exists());
    });
}

#[test]
fn c6_builds_the_user_path_from_the_host_facts_euid() {
    bounded(|| {
        let mut host = Host::new();
        host.facts.euid = effective_uid().wrapping_add(1);
        host.assert_refused(is_lock_directory);
    });
}

#[test]
fn c6_refusals_apply_even_when_the_lock_directory_already_exists() {
    bounded(|| {
        let mut host = Host::new();
        make_dir(&host.lock_dir(), 0o700);
        host.facts.containerised = true;
        host.assert_refused(is_unsupported);
        host.facts.containerised = false;
        host.facts.remote_podman = Some("remote".to_string());
        host.assert_refused(is_unsupported);
        host.facts.remote_podman = None;
        host.facts.xdg_runtime_dir = Some(host.root.path().join("elsewhere"));
        host.assert_refused(|error| is_lock_directory(error) || is_unsupported(error));
        host.facts.xdg_runtime_dir = None;
        let owned = host.user_dir();
        host.facts.euid = effective_uid().wrapping_add(1);
        fs::rename(owned, host.user_dir()).expect("rename user directory");
        host.assert_refused(is_lock_directory);
    });
}

#[test]
fn c6_never_falls_back_to_xdg_runtime_dir() {
    bounded(|| {
        let mut host = Host::without_user_dir();
        let other = host.root.path().join("elsewhere");
        make_dir(&other, 0o700);
        host.facts.xdg_runtime_dir = Some(other);
        host.assert_refused(|error| is_lock_directory(error) || is_unsupported(error));
        host.facts.xdg_runtime_dir = Some(host.user_dir());
        host.assert_refused(is_lock_directory);
    });
}

#[test]
fn c6_concurrent_resolves_of_a_new_directory_all_succeed() {
    bounded(|| {
        const THREADS: usize = 8;
        for _ in 0..20 {
            let host = Host::new();
            let barrier = Barrier::new(THREADS);
            let results: Vec<_> = std::thread::scope(|scope| {
                let workers: Vec<_> = (0..THREADS)
                    .map(|_| {
                        scope.spawn(|| {
                            barrier.wait();
                            LockDomain::resolve(&host.facts)
                        })
                    })
                    .collect();
                workers.into_iter().map(|worker| worker.join()).collect()
            });
            for result in results {
                match result {
                    Ok(resolved) => {
                        let domain = resolved.expect("concurrent resolve");
                        assert_eq!(domain.dir(), host.lock_dir());
                    }
                    Err(payload) => std::panic::resume_unwind(payload),
                }
            }
            assert_eq!(mode_of(&host.lock_dir()), 0o700);
        }
    });
}

struct EnvGuard {
    saved: Vec<(&'static str, Option<OsString>)>,
}

impl EnvGuard {
    fn cleared(names: &[&'static str]) -> Self {
        let saved = names
            .iter()
            .map(|name| (*name, std::env::var_os(name)))
            .collect();
        for name in names {
            std::env::remove_var(name);
        }
        Self { saved }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (name, value) in &self.saved {
            match value {
                Some(value) => std::env::set_var(name, value),
                None => std::env::remove_var(name),
            }
        }
    }
}

const DETECTED_VARIABLES: [&str; 4] = [
    "container",
    "CONTAINER_HOST",
    "CONTAINER_CONNECTION",
    "XDG_RUNTIME_DIR",
];

#[test]
#[serial]
fn c6_detect_uses_run_user_and_the_effective_uid() {
    bounded(|| {
        let _env = EnvGuard::cleared(&DETECTED_VARIABLES);
        let facts = HostFacts::detect();
        assert_eq!(facts.runtime_root, PathBuf::from("/run/user"));
        assert_eq!(facts.euid, effective_uid());
        assert_eq!(facts.xdg_runtime_dir, None);
        assert_eq!(facts.remote_podman, None);
        let marker_file =
            Path::new("/run/.containerenv").exists() || Path::new("/.dockerenv").exists();
        assert_eq!(facts.containerised, marker_file);
    });
}

#[test]
#[serial]
fn c6_detect_reads_the_container_variable() {
    bounded(|| {
        let _env = EnvGuard::cleared(&DETECTED_VARIABLES);
        std::env::set_var("container", "podman");
        assert!(HostFacts::detect().containerised);
    });
}

#[test]
#[serial]
fn c6_detect_reads_each_remote_podman_variable() {
    bounded(|| {
        for name in ["CONTAINER_HOST", "CONTAINER_CONNECTION"] {
            let _env = EnvGuard::cleared(&DETECTED_VARIABLES);
            std::env::set_var(name, "ssh://user@example.invalid/podman.sock");
            let facts = HostFacts::detect();
            assert!(facts.remote_podman.is_some(), "{name} was ignored");
        }
    });
}

#[test]
#[serial]
fn c6_detect_reads_xdg_runtime_dir() {
    bounded(|| {
        let _env = EnvGuard::cleared(&DETECTED_VARIABLES);
        std::env::set_var("XDG_RUNTIME_DIR", "/nonexistent/runtime/dir");
        assert_eq!(
            HostFacts::detect().xdg_runtime_dir,
            Some(PathBuf::from("/nonexistent/runtime/dir"))
        );
    });
}

fn assert_open_refused(path: &Path) {
    let result = LockDomain::open(path);
    assert!(
        matches!(result, Err(LifecycleError::LockDirectory { .. })),
        "{path:?} gave {result:?}"
    );
}

#[test]
fn c7_opens_a_private_directory() {
    bounded(|| {
        let dir = tempdir();
        let domain = LockDomain::open(dir.path()).expect("open");
        assert_eq!(domain.dir(), dir.path());
        assert_eq!(mode_of(dir.path()), 0o700);
    });
}

#[test]
fn c7_opens_a_directory_whose_only_permission_bits_are_the_owners() {
    bounded(|| {
        let root = tempdir();
        let dir = root.path().join("owner-read-execute");
        make_dir(&dir, 0o500);
        let result = LockDomain::open(&dir);
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(mode_of(&dir), 0o500);
    });
}

#[test]
fn c7_refuses_any_group_or_other_permission_bit() {
    bounded(|| {
        let root = tempdir();
        for bit in [0o040, 0o020, 0o010, 0o004, 0o002, 0o001] {
            let mode = 0o700 | bit;
            let dir = root.path().join(format!("{mode:o}"));
            make_dir(&dir, mode);
            assert_open_refused(&dir);
            assert_eq!(mode_of(&dir), mode, "open must not repair permissions");
        }
        for mode in [0o750, 0o755, 0o770, 0o777, 0o707] {
            let dir = root.path().join(format!("wide-{mode:o}"));
            make_dir(&dir, mode);
            assert_open_refused(&dir);
        }
    });
}

#[test]
fn c7_refuses_a_missing_path_without_creating_it() {
    bounded(|| {
        let root = tempdir();
        let missing = root.path().join("missing");
        assert_open_refused(&missing);
        assert!(!missing.exists());
    });
}

#[test]
fn c7_refuses_a_regular_file() {
    bounded(|| {
        let root = tempdir();
        let file = root.path().join("file");
        fs::write(&file, b"").expect("write file");
        chmod(&file, 0o700);
        assert_open_refused(&file);
    });
}

#[test]
fn c7_refuses_a_symlink_to_a_private_directory() {
    bounded(|| {
        let root = tempdir();
        let real = root.path().join("real");
        make_dir(&real, 0o700);
        let link = root.path().join("link");
        symlink(&real, &link).expect("symlink");
        assert_open_refused(&link);
        assert!(LockDomain::open(&real).is_ok());
    });
}

#[test]
fn c7_refuses_a_dangling_symlink() {
    bounded(|| {
        let root = tempdir();
        let target = root.path().join("absent");
        let link = root.path().join("link");
        symlink(&target, &link).expect("symlink");
        assert_open_refused(&link);
        assert!(!target.exists());
    });
}

#[test]
fn c7_refuses_a_private_directory_owned_by_another_user() {
    bounded(|| {
        let scratch = tempdir();
        let chowned = (effective_uid() == 0)
            .then(|| {
                let dir = scratch.path().join("foreign");
                make_dir(&dir, 0o700);
                std::os::unix::fs::chown(&dir, Some(65_534), None)
                    .ok()
                    .map(|()| dir)
            })
            .flatten();
        let foreign = chowned.or_else(|| {
            [
                "/var/lib/private",
                "/var/cache/private",
                "/var/log/private",
                "/root",
                "/proc/1/fd",
                "/proc/1/map_files",
            ]
            .into_iter()
            .map(PathBuf::from)
            .find(|path| {
                fs::symlink_metadata(path).is_ok_and(|m| {
                    m.is_dir() && m.uid() != effective_uid() && m.mode() & 0o077 == 0
                })
            })
        });
        match foreign {
            Some(dir) => assert_open_refused(&dir),
            None => {
                let own = LockDomain::open(scratch.path());
                assert!(own.is_ok(), "{own:?}");
            }
        }
    });
}

#[test]
fn c5_bounds_the_durations_that_reach_shell_arithmetic() {
    bounded(|| {
        let limit = u64::try_from(i32::MAX).expect("positive");
        let at = with(|c| {
            c.heartbeat_ttl = Duration::from_secs(limit);
            c.stop_grace = Duration::from_secs(limit);
        });
        let result = at.validate();
        assert!(result.is_ok(), "{result:?}");
        for seconds in [limit + 1, u64::MAX] {
            let ttl = with(|c| c.heartbeat_ttl = Duration::from_secs(seconds));
            let grace = with(|c| c.stop_grace = Duration::from_secs(seconds));
            for config in [ttl, grace] {
                let result = config.validate();
                assert!(
                    matches!(result, Err(LifecycleError::InvalidConfig(_))),
                    "{config:?} gave {result:?}"
                );
            }
        }
    });
}

#[test]
fn c3_rejects_devices_that_reach_into_the_state_directory() {
    bounded(|| {
        for device in [
            "/run/nanna",
            "/run/nanna/beat",
            "/run/nanna/beat:rwm",
            "/run/nanna/beat:",
            "/run/nanna/beat::rwm",
            "/run/nanna/beat:/",
            "/run/nanna/beat:.",
            "/dev/null:/run/nanna",
            "/dev/null:/run/nanna/beat",
            "/dev/null:/run/nanna/expired:rwm",
            "/dev/null://run/./nanna/expiring",
            "/dev/null:/dev/../run/nanna/beat",
            "/dev/null:run/nanna/beat",
            "nvidia.com/gpu=all:/run/nanna/beat",
        ] {
            assert_invalid_spec(device, |spec| spec.devices = vec![device.to_string()]);
            assert_invalid_spec(device, |spec| {
                spec.devices = vec!["/dev/kfd".to_string(), device.to_string()];
            });
        }
    });
}

#[test]
fn c3_accepts_devices_that_stay_outside_the_state_directory() {
    bounded(|| {
        for device in [
            "nvidia.com/gpu=all",
            "nvidia.com/gpu=0:0",
            "/dev/kfd:rw",
            "/dev/sdc:/dev/xvdc",
            "/dev/sdc:/dev/xvdc:rwm",
            "/dev/null:/run/nannax",
            "/dev/null:/run",
            "/run/nanna/host-side:/dev/elsewhere",
        ] {
            assert_accepted(device, |spec| spec.devices = vec![device.to_string()]);
        }
    });
}

#[test]
fn c7_refuses_a_relative_path_for_being_relative() {
    bounded(|| {
        let result = LockDomain::open(Path::new("."));
        let described = format!("{result:?}");
        assert!(
            matches!(result, Err(LifecycleError::LockDirectory { .. })),
            "{described}"
        );
        assert!(described.contains("not absolute"), "{described}");
    });
}

#[test]
fn c7_refuses_a_private_directory_whose_path_is_not_utf8() {
    use std::os::unix::ffi::OsStringExt;
    bounded(|| {
        let scratch = tempdir();
        let dir = scratch
            .path()
            .join(OsString::from_vec(b"locks-\xff".to_vec()));
        make_dir(&dir, 0o700);
        let result = LockDomain::open(&dir);
        let described = format!("{result:?}");
        assert!(
            matches!(result, Err(LifecycleError::LockDirectory { .. })),
            "{described}"
        );
        assert!(described.contains("not UTF-8"), "{described}");
    });
}

#[test]
fn c6_refuses_a_user_directory_it_cannot_create_the_lock_directory_in() {
    bounded(|| {
        let host = Host::new();
        chmod(&host.user_dir(), 0o500);
        let result = LockDomain::resolve(&host.facts);
        chmod(&host.user_dir(), 0o700);
        if effective_uid() == 0 {
            assert!(result.is_ok(), "{result:?}");
        } else {
            assert!(
                matches!(result, Err(LifecycleError::LockDirectory { .. })),
                "{result:?}"
            );
            assert!(!host.user_dir().join(LOCK_DIR_NAME).exists());
        }
    });
}

#[test]
fn c1_rejects_a_port_behind_a_prefix_and_a_name_too_long_once_tagged() {
    bounded(|| {
        let too_long = "a".repeat(250);
        assert_invalid_model(&[
            "library/host:5000/model",
            "registry.ollama.ai/host:5000/model:tag",
            &too_long,
        ]);
        let longest = "a".repeat(248);
        assert_parses(&[(&longest, &format!("{longest}:latest"))]);
    });
}
