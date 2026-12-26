use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::AtomicBool;
use std::sync::mpsc;
use std::time::Duration;

use reims_restore::pipeline::{self, Event, Restore};

const PART: &[u8] = b"disk bytes from the first restore";
const TIMEOUT: Duration = Duration::from_secs(15);

// Reap only the process this test started, including on assertion failure or timeout.
struct TestChild(Child);

impl Drop for TestChild {
    fn drop(&mut self) {
        if let Err(error) = self.0.kill() {
            eprintln!("stop restore test holder: {error}");
        }
        if let Err(error) = self.0.wait() {
            eprintln!("reap restore test holder: {error}");
        }
    }
}

#[test]
#[ignore = "started as the lock holder by the cross-process test"]
fn holder() {
    let Some(dir) = std::env::var_os("REIMS_TEST_RESTORE_DIR").map(PathBuf::from) else {
        return;
    };
    let job = Restore {
        ipsw: dir.join("missing.ipsw"),
        dir,
        disk_size: pipeline::MIN_DISK,
        ecid: None,
    };
    let result = pipeline::run(
        &job,
        &mut |event| {
            if matches!(event, Event::Step(s) if s == "Reading the IPSW") {
                fs::write(job.dir.join("disk.img.part"), PART).expect("stage holder disk");
                println!("\nREADY");
                io::stdout().flush().expect("signal holder readiness");
                io::stdin()
                    .read_exact(&mut [0])
                    .expect("parent must keep stdin open");
            }
        },
        &AtomicBool::new(false),
    );
    panic!("holder returned before it was killed: {result:?}");
}

// The restore library is also the entry point for upgrades. It has no standalone CLI.
fn restore_error(ipsw: &Path, dir: &Path) -> anyhow::Result<String> {
    let job = Restore {
        ipsw: ipsw.into(),
        dir: dir.into(),
        disk_size: pipeline::MIN_DISK,
        ecid: None,
    };
    let mut events = Vec::new();
    let err = pipeline::run(
        &job,
        &mut |event| events.push(event),
        &AtomicBool::new(false),
    )
    .expect_err("the test IPSW does not exist");
    if err.to_string().contains("restore lock") || err.to_string().contains("another restore") {
        assert!(events.is_empty(), "{events:?}");
    } else {
        assert_eq!(
            events.first(),
            Some(&Event::Step("Reading the IPSW".into()))
        );
    }
    Ok(format!("{err:#}"))
}

#[test]
fn a_link_at_the_lock_name_is_refused_before_any_events() -> anyhow::Result<()> {
    let root = std::env::temp_dir().join(format!("reims-restore-lock-{}", uuid::Uuid::new_v4()));
    let job = Restore {
        dir: root.join("vm"),
        ipsw: root.join("missing.ipsw"),
        disk_size: pipeline::MIN_DISK,
        ecid: None,
    };
    fs::create_dir_all(&job.dir)?;
    let disk = job.dir.join(pipeline::DISK);
    #[cfg(unix)]
    std::os::unix::fs::symlink(&disk, job.dir.join(".reims-restore.lock"))?;
    #[cfg(windows)]
    {
        fs::create_dir(root.join("target"))?;
        let junction = Command::new("cmd.exe")
            .current_dir(&root)
            .args([
                "/d",
                "/c",
                "mklink",
                "/J",
                r"vm\.reims-restore.lock",
                "target",
            ])
            .output()?;
        assert!(junction.status.success(), "{junction:?}");
    }

    let err = pipeline::run(
        &job,
        &mut |e| panic!("unexpected event: {e:?}"),
        &AtomicBool::new(false),
    )
    .expect_err("lock protection must refuse this operation");
    assert!(err.to_string().contains("open restore lock"), "{err:#}");
    #[cfg(windows)]
    assert_eq!(
        err.root_cause().to_string(),
        "restore lock is a reparse point"
    );
    #[cfg(unix)]
    assert_eq!(
        err.downcast_ref::<io::Error>()
            .expect("symlink error")
            .raw_os_error(),
        Some(libc::ELOOP)
    );
    assert!(!disk.try_exists()?);
    let lock = job.dir.join(".reims-restore.lock");
    #[cfg(windows)]
    fs::remove_dir(&lock)?;
    #[cfg(unix)]
    fs::remove_file(&lock)?;
    fs::create_dir(&lock)?;
    let err = restore_error(&job.ipsw, &job.dir)?;
    assert!(err.contains("open restore lock"), "{err}");
    fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn another_restore_is_excluded_until_the_holder_exits() -> anyhow::Result<()> {
    let root = std::env::temp_dir().join(format!("reims-restore-lock-{}", uuid::Uuid::new_v4()));
    let dir = root.join("vm");
    fs::create_dir_all(&dir)?;
    let mut holder = TestChild(
        Command::new(std::env::current_exe()?)
            .args(["--ignored", "--exact", "holder", "--nocapture"])
            .env("REIMS_TEST_RESTORE_DIR", &dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?,
    );
    let stdout = holder.0.stdout.take().expect("piped holder stdout");
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            if line.expect("read holder readiness") == "READY" {
                tx.send(()).expect("the parent is waiting for the lock");
                return;
            }
        }
    });
    rx.recv_timeout(TIMEOUT).expect("holder never became ready");

    let missing = root.join("missing.ipsw");
    let part = dir.join("disk.img.part");
    let lock = dir.join(".reims-restore.lock");
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::ERROR_SHARING_VIOLATION;
        for error in [
            fs::rename(&lock, dir.join("moved.lock"))
                .expect_err("lock protection must refuse this operation"),
            fs::remove_file(&lock).expect_err("lock protection must refuse this operation"),
        ] {
            assert_eq!(error.raw_os_error(), Some(ERROR_SHARING_VIOLATION as i32));
        }
    }
    let busy = restore_error(&missing, &dir)?;
    assert!(
        busy.contains(&format!("another restore is using {}", dir.display())),
        "{busy}"
    );
    assert!(!busy.contains("Reading the IPSW"), "{busy}");
    assert!(holder.0.try_wait()?.is_none());
    assert!(lock.is_file());
    assert_eq!(fs::read(&part)?, PART);
    assert_eq!(fs::read_dir(&dir)?.count(), 2);

    fs::create_dir(root.join("other"))?;
    let other = restore_error(&missing, &root.join("other"))?;
    assert!(
        other.contains(&format!("open {}", missing.display())),
        "{other}"
    );

    holder.0.kill()?;
    assert!(!holder.0.wait()?.success());
    assert!(lock.is_file());
    let retry = restore_error(&missing, &dir)?;
    assert!(
        retry.contains(&format!("open {}", missing.display())),
        "{retry}"
    );
    assert_eq!(fs::read(&part)?, PART);

    fs::remove_dir_all(root)?;
    Ok(())
}
