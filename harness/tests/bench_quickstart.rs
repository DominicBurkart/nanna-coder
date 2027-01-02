#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output};

const NANNA: &str = r#"#!/bin/sh
[ "$1" = init ] && exit 0
runs=$(cat "$FAKE/runs" 2>/dev/null || echo 0)
echo $((runs + 1)) >"$FAKE/runs"
case "$runs" in
0) fn=sub ;;
1) fn=wrong ;;
2) echo 'Error: "spawn refused: block: other"' >&2; exit 1 ;;
*) echo 'Error: "no model"' >&2; exit 1 ;;
esac
mkdir -p "$(dirname "$NANNA_DELEGATIONS_PATH")"
echo '{"wall_time_ms":0}' >"$NANNA_DELEGATIONS_PATH"
cat <<END
diff --git a/src/lib.rs b/src/lib.rs
--- a/src/lib.rs
+++ b/src/lib.rs
@@ -1,3 +1,4 @@
 pub fn add(a: i32, b: i32) -> i32 {
     a + b
 }
+pub fn $fn(a: i32, b: i32) -> i32 { a - b }
END
"#;

const CARGO: &str = "#!/bin/sh\ngrep -q 'fn sub(' src/lib.rs || { echo no sub; exit 1; }\n";

fn bench(tools: &[(&str, &str)], path: &str) -> Output {
    let dir = tempfile::tempdir().unwrap();
    for (name, body) in tools {
        let file = dir.path().join(name);
        std::fs::write(&file, body).unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../scripts/bench-quickstart.sh");
    let mut command = Command::new("bash");
    command.arg(script).arg(dir.path().join("nanna"));
    command.args(["http://127.0.0.1:9", "m", "4"]);
    command.env("PATH", format!("{}:{path}", dir.path().display()));
    command.env("FAKE", dir.path()).env("TMPDIR", dir.path());
    command.env_remove("GIT_DIR").env_remove("GIT_INDEX_FILE");
    command.output().unwrap()
}

#[test]
fn each_attempt_is_reported_as_passed_failed_refused_or_an_error() {
    let path = std::env::var("PATH").unwrap();
    let out = bench(&[("nanna", NANNA), ("cargo", CARGO)], &path);
    let table = String::from_utf8(out.stdout).unwrap();
    let errors = String::from_utf8(out.stderr).unwrap();
    assert!(out.status.success(), "{errors}");
    let verdicts: Vec<&str> = table.lines().filter_map(|l| l.split('\t').nth(1)).collect();
    assert_eq!(verdicts, ["verdict", "pass", "fail", "refused", "error"]);
    assert!(errors.contains("no sub"), "{errors}");
    assert!(errors.contains("no model"), "{errors}");
}
