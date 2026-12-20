//! Start the process with glibc's huge-page malloc setting.
//!
//! On Linux with glibc, `GLIBC_TUNABLES=glibc.malloc.hugetlb=1` makes malloc
//! `madvise(MADV_HUGEPAGE)` the memory it maps, so the kernel backs the heap
//! with 2 MiB transparent huge pages. The engine's heap is large and touched
//! all over (object tables, bytecode, GC marking), so fewer TLB misses pay
//! off: on the console benchmark the median run went from ~1.57 s to ~1.42 s
//! (8–9% faster) for ~4.5% more peak RSS.
//!
//! glibc reads tunables only while the process starts, and safe Rust cannot
//! call `madvise` itself, so [`start_with_hugepage_malloc`] — called first
//! thing in `main` — re-executes the current binary (`/proc/self/exe`, same
//! argv including argv[0], same fds, same pid) once with the tunable added to
//! the environment. It does nothing when:
//!
//! - the build is not Linux + glibc (musl, macOS, Windows, wasm);
//! - `CHIDORI_NO_HUGEPAGES` is set to anything but `""`/`0` (the opt-out);
//! - `GLIBC_TUNABLES` already names `glibc.malloc.hugetlb` (whatever value
//!   the user chose is kept; this is also what stops a second re-exec, and why
//!   child `chidori` processes — e.g. the isolate worker — never re-exec: they
//!   inherit the tunable);
//! - the kernel's transparent-huge-page mode is not `madvise`: under `never`
//!   there are no huge pages, and under `always` glibc ignores the tunable
//!   (it only applies it in `madvise` mode) because the kernel already does
//!   the work — so a re-exec would buy nothing;
//! - this process is itself the result of the re-exec (`CHIDORI_HUGEPAGE_REEXEC`
//!   guard; removed from the environment right away so processes chidori
//!   spawns do not see it).
//!
//! If the exec fails the process just carries on without huge pages.
//!
//! `GLIBC_TUNABLES` is left in place, so programs chidori spawns inherit the
//! setting. It only changes how glibc's malloc advises the kernel, is ignored
//! by non-glibc programs and by setuid programs, and lets child chidori
//! processes start without a second exec.
//!
//! Set `CHIDORI_HUGEPAGE_DEBUG=1` to print the decision to stderr.
//!
//! This is safe Rust (`CommandExt::exec`); the crate stays `forbid(unsafe_code)`.

/// Opt-out: set to a non-empty value other than `0` to skip the re-exec.
pub const OPT_OUT_VAR: &str = "CHIDORI_NO_HUGEPAGES";
/// Set on the re-executed process so it can never exec again.
pub const GUARD_VAR: &str = "CHIDORI_HUGEPAGE_REEXEC";
/// Print the decision to stderr.
pub const DEBUG_VAR: &str = "CHIDORI_HUGEPAGE_DEBUG";

const TUNABLE: &str = "glibc.malloc.hugetlb";
const THP_ENABLED: &str = "/sys/kernel/mm/transparent_hugepage/enabled";

/// Re-execute the process once with `glibc.malloc.hugetlb=1` when that helps
/// (see the module docs). Call it first thing in a binary's `main`, before any
/// thread is spawned or any output is written. Returns normally when no
/// re-exec happens (or the exec failed); otherwise it does not return.
pub fn start_with_hugepage_malloc() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    imp::run();
}

/// The decision, separated from the environment for testing. `Ok` holds the
/// new `GLIBC_TUNABLES` value to exec with; `Err` why there is no re-exec.
pub fn decide(
    tunables: Option<&std::ffi::OsStr>,
    opt_out: Option<&std::ffi::OsStr>,
    guard: bool,
    thp_enabled: Option<&str>,
) -> Result<String, &'static str> {
    if guard {
        return Err("already re-executed");
    }
    if opt_out.is_some_and(|v| !v.is_empty() && v != "0") {
        return Err("opted out");
    }
    let existing = match tunables {
        None => "",
        Some(v) => v.to_str().ok_or("GLIBC_TUNABLES is not UTF-8")?,
    };
    if existing
        .split(':')
        .any(|t| t.split('=').next() == Some(TUNABLE))
    {
        return Err("GLIBC_TUNABLES already sets glibc.malloc.hugetlb");
    }
    match thp_enabled.and_then(thp_mode) {
        Some("madvise") => {}
        Some("always") => return Err("THP mode is `always` (glibc ignores the tunable)"),
        Some("never") => return Err("THP mode is `never`"),
        _ => return Err("THP mode unknown"),
    }
    Ok(if existing.is_empty() {
        format!("{TUNABLE}=1")
    } else {
        format!("{existing}:{TUNABLE}=1")
    })
}

/// The bracketed word of `/sys/kernel/mm/transparent_hugepage/enabled`,
/// e.g. `always [madvise] never` → `madvise`.
fn thp_mode(s: &str) -> Option<&str> {
    let start = s.find('[')? + 1;
    let len = s[start..].find(']')?;
    Some(&s[start..start + len])
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
mod imp {
    use super::*;
    use std::os::unix::process::CommandExt;

    pub(super) fn run() {
        let debug = std::env::var_os(DEBUG_VAR).is_some();
        let guard = std::env::var_os(GUARD_VAR).is_some();
        if guard {
            // Single-threaded here (first thing in `main`), so this is sound.
            std::env::remove_var(GUARD_VAR);
        }
        let thp = if guard {
            None
        } else {
            std::fs::read_to_string(THP_ENABLED).ok()
        };
        let decision = decide(
            std::env::var_os("GLIBC_TUNABLES").as_deref(),
            std::env::var_os(OPT_OUT_VAR).as_deref(),
            guard,
            thp.as_deref(),
        );
        let tunables = match decision {
            Ok(t) => t,
            Err(reason) => {
                if debug {
                    eprintln!("chidori-hugepages: no re-exec: {reason}");
                }
                return;
            }
        };
        if debug {
            eprintln!("chidori-hugepages: re-exec with GLIBC_TUNABLES={tunables}");
        }
        let mut args = std::env::args_os();
        let mut cmd = std::process::Command::new("/proc/self/exe");
        if let Some(argv0) = args.next() {
            cmd.arg0(argv0);
        }
        // `exec` only returns on failure.
        let err = cmd
            .args(args)
            .env("GLIBC_TUNABLES", &tunables)
            .env(GUARD_VAR, "1")
            .exec();
        if debug {
            eprintln!("chidori-hugepages: exec failed, continuing: {err}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;

    const MADVISE: Option<&str> = Some("always [madvise] never\n");

    #[test]
    fn appends_to_existing_tunables() {
        assert_eq!(
            decide(None, None, false, MADVISE).as_deref(),
            Ok("glibc.malloc.hugetlb=1")
        );
        assert_eq!(
            decide(
                Some(OsStr::new("glibc.malloc.arena_max=2")),
                None,
                false,
                MADVISE
            )
            .as_deref(),
            Ok("glibc.malloc.arena_max=2:glibc.malloc.hugetlb=1")
        );
    }

    #[test]
    fn skips() {
        assert!(decide(None, None, true, MADVISE).is_err());
        assert!(decide(None, Some(OsStr::new("1")), false, MADVISE).is_err());
        assert!(decide(None, Some(OsStr::new("0")), false, MADVISE).is_ok());
        assert!(decide(
            Some(OsStr::new("glibc.malloc.hugetlb=0")),
            None,
            false,
            MADVISE
        )
        .is_err());
        assert!(decide(None, None, false, Some("[always] madvise never")).is_err());
        assert!(decide(None, None, false, Some("always madvise [never]")).is_err());
        assert!(decide(None, None, false, None).is_err());
    }
}
