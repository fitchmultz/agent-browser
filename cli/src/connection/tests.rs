use std::env;
use std::process::Command;

const SOCKET_TEST_DIR: &str = "TEST_CONNECTION_SOCKET_DIR";

fn socket_test_dir() -> tempfile::TempDir {
    // A long TMPDIR can exceed the Unix socket path limit on macOS.
    #[cfg(unix)]
    let dir = tempfile::tempdir_in("/tmp");
    #[cfg(not(unix))]
    let dir = tempfile::tempdir();
    dir.unwrap()
}

fn socket_test_command(name: &str, dir: &std::path::Path, image: Option<&str>) -> Command {
    let source = env::current_exe().unwrap();
    let executable = if let Some(image) = image {
        let path = dir.join(image);
        std::fs::copy(source, &path).unwrap();
        path
    } else {
        source
    };
    let mut cmd = Command::new(executable);
    cmd.args(["--exact", name])
        .env(SOCKET_TEST_DIR, dir)
        .env("AGENT_BROWSER_SOCKET_DIR", dir)
        .env_remove("AGENT_BROWSER_NAMESPACE")
        .env_remove("XDG_RUNTIME_DIR");
    cmd
}

// Run env-dependent tests in their own process so no other test can read
// this test's socket configuration or change it while a daemon is listening.
macro_rules! socket_test {
    (
        $(image = $image:literal;)?
        $(#[$meta:meta])*
        fn $name:ident() $body:block
    ) => {
        $(#[$meta])*
        #[test]
        fn $name() {
            if std::env::var_os(super::SOCKET_TEST_DIR).is_some() {
                $body
            } else {
                let dir = super::socket_test_dir();
                // libtest names omit the crate prefix returned by module_path!.
                let (_, module) = module_path!().split_once("::").unwrap();
                let name = format!("{module}::{}", stringify!($name));
                let image = [$($image,)?].first().copied();
                let output = super::socket_test_command(&name, dir.path(), image).output().unwrap();
                let stdout = String::from_utf8_lossy(&output.stdout);
                assert!(
                    output.status.success() && stdout.lines().any(|line| line == "running 1 test"),
                    "{name} failed:\n{stdout}{}",
                    String::from_utf8_lossy(&output.stderr),
                );
            }
        }
    };
}

mod config;
#[cfg(unix)]
mod lifecycle;
mod locks;
mod timeouts;
mod transport;
