//! The `chidori` binary re-executes itself once at startup with glibc's
//! huge-page malloc tunable (`chidori_js::hugepage_malloc`). Check that a run
//! works with and without the opt-out, that the re-exec happens at most once
//! (including across the isolate worker child, which inherits the tunable),
//! and that a user-set tunable is left alone.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const REEXEC: &str = "chidori-hugepages: re-exec with";

fn project() -> (PathBuf, PathBuf) {
    let dir = std::env::temp_dir().join(format!(
        "chidori-hugepages-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&dir).unwrap();
    let agent = dir.join("agent.ts");
    fs::write(
        &agent,
        r#"
            export async function agent(input, chidori) {
                const xs = [];
                for (let i = 0; i < 1000; i++) xs.push({ i });
                return { sum: xs.reduce((a, x) => a + x.i, 0) };
            }
        "#,
    )
    .unwrap();
    (dir, agent)
}

fn run(dir: &Path, agent: &Path, envs: &[(&str, &str)]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_chidori"));
    cmd.args(["run", agent.to_str().unwrap(), "--input", "{}"])
        .current_dir(dir)
        .env_remove("GLIBC_TUNABLES")
        .env_remove("CHIDORI_NO_HUGEPAGES")
        .env_remove("CHIDORI_HUGEPAGE_REEXEC")
        .env("CHIDORI_HUGEPAGE_DEBUG", "1");
    for (k, v) in envs {
        cmd.env(k, v);
    }
    let out = cmd.output().unwrap();
    assert!(
        out.status.success(),
        "chidori run failed\nstatus: {}\nstdout:\n{}\nstderr:\n{}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("499500"),
        "unexpected output: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    out
}

fn reexecs(out: &Output) -> usize {
    String::from_utf8_lossy(&out.stderr).matches(REEXEC).count()
}

/// Whether this machine is one where the binary should re-exec.
fn expect_reexec() -> bool {
    cfg!(all(target_os = "linux", target_env = "gnu"))
        && fs::read_to_string("/sys/kernel/mm/transparent_hugepage/enabled")
            .is_ok_and(|s| s.contains("[madvise]"))
}

#[test]
fn reexecs_at_most_once_and_honors_opt_out() {
    let (dir, agent) = project();

    let out = run(&dir, &agent, &[]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    if expect_reexec() {
        assert_eq!(reexecs(&out), 1, "stderr:\n{stderr}");
        assert!(
            stderr.contains("no re-exec: already re-executed"),
            "stderr:\n{stderr}"
        );
    } else {
        assert_eq!(reexecs(&out), 0, "stderr:\n{stderr}");
    }

    let out = run(&dir, &agent, &[("CHIDORI_NO_HUGEPAGES", "1")]);
    assert_eq!(reexecs(&out), 0);

    // A tunable the user already chose (even `=0`) is kept as is.
    let out = run(
        &dir,
        &agent,
        &[("GLIBC_TUNABLES", "glibc.malloc.hugetlb=0")],
    );
    assert_eq!(reexecs(&out), 0);

    fs::remove_dir_all(dir).ok();
}
