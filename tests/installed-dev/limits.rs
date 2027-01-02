use std::fs::read_to_string;

#[test]
fn a_check_is_confined() {
    let status = read_to_string("/proc/self/status").unwrap();
    for line in ["CapEff:\t0000000000000000", "NoNewPrivs:\t1"] {
        assert!(status.contains(line), "{line}: {status}");
    }
    assert!(!status.contains("Uid:\t0\t"));
    let env: Vec<String> = std::env::vars().map(|(k, v)| format!("{k}={v}")).collect();
    assert!(!env.iter().any(|v| v.contains("canary")), "{env:?}");
    let links = std::fs::read_dir("/sys/class/net").unwrap();
    let links: Vec<_> = links.map(|link| link.unwrap().file_name()).collect();
    assert_eq!(links, ["lo"]);
    let mounts = read_to_string("/proc/mounts").unwrap();
    assert!(!mounts.contains("podman.sock"), "{mounts}");
    let limit = |name: &str| read_to_string(format!("/sys/fs/cgroup/{name}"));
    assert_eq!(limit("memory.max").unwrap().trim(), "8589934592");
    assert_eq!(limit("pids.max").unwrap().trim(), "4096");
    std::fs::write(".git", "overwritten").unwrap();
    std::fs::write("written-by-a-check", "").unwrap();
}
