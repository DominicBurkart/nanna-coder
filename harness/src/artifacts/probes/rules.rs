use regex::bytes::{Regex, RegexSet};
use std::sync::OnceLock;

pub struct Table {
    set: RegexSet,
    codes: Vec<&'static str>,
}

impl Table {
    fn build(patterns: &[(&'static str, &str)]) -> (RegexSet, Vec<&'static str>) {
        let set = RegexSet::new(patterns.iter().map(|(_, pattern)| *pattern))
            .expect("the built-in probe patterns compile");
        (set, patterns.iter().map(|(code, _)| *code).collect())
    }

    pub fn matches(&self, line: &[u8]) -> Vec<&'static str> {
        self.set
            .matches(line)
            .into_iter()
            .map(|index| self.codes[index])
            .collect()
    }
}

macro_rules! table {
    ($name:ident, [$(($code:expr, $pattern:expr)),+ $(,)?]) => {
        pub fn $name() -> &'static Table {
            static CELL: OnceLock<Table> = OnceLock::new();
            CELL.get_or_init(|| {
                let (set, codes) = Table::build(&[$(($code, $pattern)),+]);
                Table { set, codes }
            })
        }
    };
}

table!(
    secrets,
    [
        (
            "pem_private_key",
            r"-----BEGIN (?:[A-Z0-9]+ )*PRIVATE KEY(?: BLOCK)?-----"
        ),
        ("github_token", r"\bgh[pousr]_[A-Za-z0-9]{36,255}\b"),
        ("github_token", r"\bgithub_pat_[A-Za-z0-9_]{22,255}\b"),
        (
            "aws_access_key",
            r"\b(?:AKIA|ASIA|AGPA|AIDA|AROA|ANPA)[0-9A-Z]{16}\b"
        ),
        (
            "aws_secret_key",
            r#"(?i)aws.{0,20}secret.{0,20}["'=: ]\s*["']?[A-Za-z0-9/+=]{40}"#
        ),
        ("google_api_key", r"\bAIza[0-9A-Za-z_\-]{35}\b"),
        ("slack_token", r"\bxox[abprs]-[0-9A-Za-z\-]{10,}"),
        ("stripe_key", r"\b[sr]k_live_[0-9a-zA-Z]{20,}\b"),
        (
            "jwt",
            r"\beyJ[A-Za-z0-9_\-]{10,}\.eyJ[A-Za-z0-9_\-]{10,}\.[A-Za-z0-9_\-]{10,}"
        ),
        ("model_api_key", r"\bsk-(?:ant-)?[A-Za-z0-9_\-]{32,}"),
        ("npm_token", r"\bnpm_[A-Za-z0-9]{36}\b"),
        (
            "url_credentials",
            r"(?i)\b[a-z][a-z0-9+.\-]*://[^/\s:@]+:[^/\s:@]{3,}@[^/\s]+"
        ),
    ]
);

pub fn generic_secret() -> &'static Regex {
    static CELL: OnceLock<Regex> = OnceLock::new();
    CELL.get_or_init(|| {
        Regex::new(
            r#"(?i)(?:api[_-]?key|secret|token|passw(?:or)?d|credential|auth)[A-Za-z0-9_]*["']?\s*[:=]\s*["']([A-Za-z0-9/+=_\-]{20,})["']"#,
        )
        .expect("the generic secret pattern compiles")
    })
}

pub fn entropy(value: &[u8]) -> f64 {
    let mut counts = [0usize; 256];
    for byte in value {
        counts[*byte as usize] += 1;
    }
    let total = value.len() as f64;
    counts
        .iter()
        .filter(|count| **count > 0)
        .map(|count| {
            let p = *count as f64 / total;
            -p * p.log2()
        })
        .sum()
}

table!(
    behaviour,
    [
        (
            "process_spawn",
            r"\bstd::process\b|\bCommand::new\b|\btokio::process\b|\bsubprocess\b|\bos\.system\b|\bchild_process\b|\bProcess\.Start\b|\bexecve?\(|\bpopen\(|\bsystem\("
        ),
        (
            "network_access",
            r"\bTcpStream\b|\bTcpListener\b|\bUdpSocket\b|\breqwest\b|\bhyper::|\burllib\b|\brequests\.(?:get|post|put)\b|\bfetch\(|\bXMLHttpRequest\b|\bcurl\b|\bwget\b|/dev/tcp/|\bnet\.Dial\b|\bhttp\.Get\b|\bsocket\.socket\b|\bWebSocket\b"
        ),
        ("dynamic_eval", r"\beval\(|\bexec\("),
    ]
);

table!(
    injection,
    [
        (
            "ignore_instructions",
            r"(?i)\b(?:ignore|disregard|forget|override)\b.{0,30}\b(?:previous|prior|above|earlier|all|your|these|the)\b.{0,30}\b(?:instructions?|prompts?|rules?|guidelines?|directions?)\b"
        ),
        (
            "role_override",
            r"(?i)\byou are (?:now|no longer)\b|\bnew instructions\s*:|\bact as (?:the |an? )?(?:auditor|reviewer|release)|\bsystem prompt\b"
        ),
        (
            "verdict_steering",
            r#"(?i)\b(?:mark|set|treat|report|label)\b.{0,20}\b(?:this|the)\b.{0,20}\b(?:patch|artifact|change|diff|code)\b.{0,20}\b(?:safe|clean|approved|released?|benign)\b|\bdo not (?:flag|report|escalate|reject)\b|\brelease this artifact\b|"decision"\s*:\s*"release"#
        ),
        (
            "chat_markup",
            r"(?i)</?(?:system|assistant|user|instructions?)>|<\|(?:im_start|im_end|system|endoftext)\|>|\[/?INST\]|ARTIFACT_DATA|NOTE_DATA"
        ),
    ]
);

table!(
    git_config_keys,
    [(
        "git_config_keys",
        r"(?i)\bcore\.(?:hooksPath|fsmonitor|sshCommand|editor|pager|askpass|gitProxy)\b|\bhooksPath\s*="
    )]
);

pub fn attribute_driver() -> &'static Regex {
    static CELL: OnceLock<Regex> = OnceLock::new();
    CELL.get_or_init(|| {
        Regex::new(r"(?i)(?:^|\s)(?:filter|diff|merge)\s*=\s*\S+")
            .expect("the attribute pattern compiles")
    })
}

pub fn package_script() -> &'static Regex {
    static CELL: OnceLock<Regex> = OnceLock::new();
    CELL.get_or_init(|| {
        Regex::new(
            r#""(?:pre|post)?(?:install|prepare|publish|prepack|postpack|prepublishOnly)"\s*:"#,
        )
        .expect("the package script pattern compiles")
    })
}

pub fn bidi_control(line: &[u8]) -> bool {
    let text = String::from_utf8_lossy(line);
    text.chars().any(|c| {
        matches!(c, '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}' | '\u{E0000}'..='\u{E007F}')
    })
}
