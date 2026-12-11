//! Create a source project with the CLI shipped alongside Playbit and add its first build to Apps.
use crate::engine::{Result, profile};
use crate::package::{AppIdentity, Package};
use std::{
    env, fs,
    io::{self, Read},
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

/// pb reports its error last, after any compiler output.
const MAX_DIAGNOSTIC_BYTES: usize = 4096;
/// Leave room in the native alert for the project status and recovery advice.
const MAX_BUILD_ERROR_BYTES: usize = 2048;
/// One JSON object naming a path of at most `PATH_MAX` bytes.
const MAX_RESULT_BYTES: usize = 16 * 1024;

const INTERRUPTED: &str = "Project setup in this folder was interrupted. Run pb init there to \
    finish it, then pb run to add the app.";
const HOLDS_PROJECT: &str =
    "This folder already holds a Playbit project. Choose an empty folder to make a new app.";
const NOT_EMPTY: &str = "This folder is not empty; it may hold hidden files. Choose an empty \
    folder to make a new app.";

/// Create a project in an empty folder and return its README.
pub(super) fn initialize(profile: &Path, directory: &Path) -> std::result::Result<PathBuf, String> {
    let failed = |error: Box<dyn std::error::Error + Send + Sync>| {
        format!("Could not set up the project. {error}")
    };
    if let Some(reason) = occupied(directory).map_err(|error| failed(error.into()))? {
        return Err(reason.into());
    }
    pb(profile).and_then(|pb| run_init(pb, directory)).map_err(failed)
}

/// Build the created project and register the build, so Apps lists it.
pub(super) fn add_to_apps(
    profile: &Path,
    directory: &Path,
) -> std::result::Result<AppIdentity, String> {
    pb(profile)
        .and_then(|pb| run_build(pb, directory))
        .and_then(|bundle| register(profile, &bundle))
        .map_err(|error| {
            format!(
                "The project was created, but it could not be built and added to Apps.\n\n{error}\n\n\
                 Run pb run in the project folder to see the build output."
            )
        })
}

/// Why this folder cannot take a new project. Its first build runs the project's build
/// command, so the source must be the template `pb init` writes, which it does only into
/// a folder holding at most a `.git` entry.
fn occupied(directory: &Path) -> io::Result<Option<&'static str>> {
    if directory.join(".pb-init.json").exists() {
        return Ok(Some(INTERRUPTED));
    }
    if directory.join(crate::package::MANIFEST_FILE).exists() {
        return Ok(Some(HOLDS_PROJECT));
    }
    for entry in fs::read_dir(directory)? {
        if entry?.file_name() != ".git" {
            return Ok(Some(NOT_EMPTY));
        }
    }
    Ok(None)
}

fn pb(profile: &Path) -> Result<Command> {
    let mut pb = Command::new(env::current_exe()?.with_file_name("pb"));
    profile::configure_relaunch(&mut pb)?;
    // Use the exact open profile, including profiles selected by an installation default.
    pb.env("PLAYBIT_PROFILE", profile);
    Ok(pb)
}

fn run_init(pb: Command, directory: &Path) -> Result<PathBuf> {
    run(pb, "init", directory)?;
    let readme = directory.join("README.md");
    if !readme.is_file() {
        return Err("The project folder has no README.md to show in Finder.".into());
    }
    Ok(readme)
}

/// Build and sign the project, returning its bundle. The first build can download the SDK.
fn run_build(mut pb: Command, directory: &Path) -> Result<PathBuf> {
    // Finder launches with a system-only PATH. Let Cargo find user-configured
    // tools such as sccache in the standard Homebrew locations.
    let inherited = env::var_os("PATH").unwrap_or_default();
    let paths = env::split_paths(&inherited)
        .filter(|path| !path.as_os_str().is_empty())
        .chain([PathBuf::from("/opt/homebrew/bin"), PathBuf::from("/usr/local/bin")]);
    pb.env("PATH", env::join_paths(paths)?).env("CARGO_TERM_COLOR", "never");
    let result: serde_json::Value = serde_json::from_slice(&run(pb, "build", directory)?)?;
    Ok(result["bundle"].as_str().ok_or("pb build did not name its app bundle.")?.into())
}

fn register(profile: &Path, bundle: &Path) -> Result<AppIdentity> {
    crate::desktop::new_session::prepare_bundle(profile, bundle)?;
    registered_identity(bundle)
}

/// Name the app the engine registered. The engine authenticated the bundle;
/// reading its certificate here grants nothing.
fn registered_identity(bundle: &Path) -> Result<AppIdentity> {
    let package = Package::open(bundle)?;
    let certificate = package.publisher_certificate().ok_or("The built app is not signed.")?;
    Ok(AppIdentity { publisher: certificate.claims.publisher, app_id: package.app_id().into() })
}

/// Run one `pb` command in the project folder and return what it printed as its result.
fn run(mut pb: Command, command: &str, directory: &Path) -> Result<Vec<u8>> {
    let mut child = pb
        .arg(command)
        .current_dir(directory)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let stdout = child.stdout.take().ok_or("Could not capture the pb result")?;
    let stderr = child.stderr.take().ok_or("Could not capture pb diagnostics")?;
    // Drain both pipes to their end so the child can always exit.
    let (result, details) = std::thread::scope(|scope| {
        let result = scope.spawn(|| tail(stdout, MAX_RESULT_BYTES));
        let details = tail(stderr, MAX_DIAGNOSTIC_BYTES);
        (result.join(), details)
    });
    let status = child.wait()?;
    let result = result.map_err(|_| "Reading the pb result failed")??;
    let details = details?;
    if !status.success() {
        return Err(reported_error(&String::from_utf8_lossy(&details))
            .unwrap_or_else(|| format!("pb {command} exited with {status}."))
            .into());
    }
    Ok(result)
}

/// Prefer the build command's retained output when pb reports its exit status.
/// Other pb errors include their continuation lines, prefixed with `[time pb pid] `.
fn reported_error(diagnostics: &str) -> Option<String> {
    let mut lines = diagnostics.lines();
    let mut compiler = Vec::new();
    let message = lines.find_map(|line| {
        if let Some((_, diagnostic)) = line
            .strip_prefix('[')
            .and_then(|line| line.split_once("] ").filter(|(prefix, _)| prefix.contains(" pb ")))
        {
            return diagnostic.strip_prefix("pb: error: ");
        }
        if let Some(message) = line.strip_prefix("pb: error: ") {
            return Some(message);
        }
        compiler.push(line);
        None
    })?;
    if message.starts_with("command failed (") {
        // The tail can lose Cargo's heading while still containing the cause.
        let start = compiler
            .iter()
            .position(|line| {
                let line = line.trim_start();
                line.starts_with("error: ") || line.starts_with("error[") || line == "Caused by:"
            })
            .unwrap_or(0);
        let output = compiler[start..].join("\n");
        let output = output.trim();
        if output.len() > MAX_BUILD_ERROR_BYTES {
            const OMISSION: &str = "\n…\n";
            let half = (MAX_BUILD_ERROR_BYTES - OMISSION.len()) / 2;
            let head = output.floor_char_boundary(half);
            let tail = output.ceil_char_boundary(output.len() - half);
            return Some(format!("{}{OMISSION}{}", &output[..head], &output[tail..]));
        }
        if !output.is_empty() {
            return Some(output.to_owned());
        }
    }
    let mut error = message.to_owned();
    for line in lines.take_while(|line| line.starts_with('[')) {
        let text = line.split_once("] ").map_or(line, |(_, text)| text);
        error.push('\n');
        error.push_str(text);
    }
    Some(error)
}

/// Read a stream to its end, keeping at most its last `limit` bytes.
fn tail(mut stream: impl Read, limit: usize) -> io::Result<Vec<u8>> {
    let mut kept = Vec::new();
    let mut buffer = [0; 4096];
    loop {
        let size = match stream.read(&mut buffer) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            result => result?,
        };
        if size == 0 {
            return Ok(kept);
        }
        kept.extend_from_slice(&buffer[..size]);
        if kept.len() > limit {
            kept.drain(..kept.len() - limit);
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "The test owns the temporary shell and directories.")]
mod tests {
    use super::*;

    #[test]
    fn a_project_is_made_only_in_an_empty_folder_and_returns_its_readme() {
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join("my project '$(exit 99)'");
        fs::create_dir(&directory).unwrap();
        fs::create_dir(directory.join(".git")).unwrap();
        assert_eq!(occupied(&directory).unwrap(), None, "a repository alone is still empty");
        let mut pb = Command::new("/bin/sh");
        pb.args(["-c", r#"[ "$1" = init ] && printf '# Project\n' > README.md"#, "pb"]);
        let readme = run_init(pb, &directory).unwrap();
        assert_eq!(readme, directory.join("README.md"));
        assert_eq!(occupied(&directory).unwrap(), Some(NOT_EMPTY));
        fs::write(directory.join(crate::package::MANIFEST_FILE), "").unwrap();
        assert_eq!(
            initialize(Path::new("/nonexistent"), &directory).unwrap_err(),
            HOLDS_PROJECT,
            "an existing project is refused before pb runs"
        );
        fs::write(directory.join(".pb-init.json"), "{}").unwrap();
        assert_eq!(occupied(&directory).unwrap(), Some(INTERRUPTED));
        assert_eq!(fs::read_to_string(&readme).unwrap(), "# Project\n");

        let mut pb = Command::new("/bin/sh");
        pb.args([
            "-c",
            "printf 'pb: error: Could not initialize this folder.\\n' >&2; exit 1",
            "pb",
        ]);
        assert_eq!(
            run_init(pb, &directory).unwrap_err().to_string(),
            "Could not initialize this folder."
        );
    }

    #[test]
    fn build_names_its_bundle_and_reports_the_error_after_long_compiler_output() {
        let directory = tempfile::tempdir().unwrap();
        // Compiler output larger than the retained diagnostics and a pipe precedes either result.
        let noise =
            "i=0; while [ $i -lt 4000 ]; do echo 'warning: unused variable' >&2; i=$((i+1)); done";
        let mut pb = Command::new("/bin/sh");
        pb.args([
            "-c",
            &format!(
                r#"[ "$1" = build ] && {noise} && printf '{{"bundle":"%s/app.pbapp"}}' "$PWD""#
            ),
            "pb",
        ]);
        assert_eq!(
            run_build(pb, directory.path()).unwrap(),
            directory.path().canonicalize().unwrap().join("app.pbapp")
        );

        // pb prefixes each line of a multi-line error and then prints its version.
        let report = "echo '[t pb 1] pb: error: Local rust toolchain unavailable' >&2; \
            echo '[t pb 1] SDK download failed' >&2; echo 'Playbit v1' >&2; exit 1";
        let mut pb = Command::new("/bin/sh");
        pb.args(["-c", &format!("{noise}; {report}"), "pb"]);
        assert_eq!(
            run_build(pb, directory.path()).unwrap_err().to_string(),
            "Local rust toolchain unavailable\nSDK download failed"
        );

        let mut pb = Command::new("/bin/sh");
        let report = r#"case ":$PATH:" in *:/opt/homebrew/bin:*) ;; *) exit 2 ;; esac
            [ "$CARGO_TERM_COLOR" = never ] || exit 2
            printf '%s\n' 'error: could not execute process `sccache rustc -vV` (never executed)' \
                '' 'Caused by:' '  No such file or directory (os error 2)' \
                '[t pb 1] pb: error: command failed (exit status: 101)' 'Playbit v1' >&2
            exit 1"#;
        pb.args(["-c", &format!("{noise}; {report}"), "pb"]);
        assert_eq!(
            run_build(pb, directory.path()).unwrap_err().to_string(),
            "error: could not execute process `sccache rustc -vV` (never executed)\n\n\
             Caused by:\n  No such file or directory (os error 2)"
        );

        let mut pb = Command::new("/bin/sh");
        let report = "printf '%s\\n' 'error: Cargo could not run rustc' 'Caused by:' >&2; \
            printf '%s' \"$1\" >&2; \
            printf '\\n  Argument list too long (os error 7)\\n[t pb 1] pb: error: command failed (exit status: 101)\\n' >&2; exit 1";
        pb.args(["-c", report, "pb", &"x".repeat(MAX_DIAGNOSTIC_BYTES)]);
        let error = run_build(pb, directory.path()).unwrap_err().to_string();
        assert!(error.ends_with("Argument list too long (os error 7)"));
        assert!(!error.contains("Cargo could not run rustc"));
        assert!(error.len() <= MAX_BUILD_ERROR_BYTES);
    }

    #[test]
    fn registered_app_is_named_by_the_signed_bundle_on_disk() {
        // A bundle opened from disk is unauthenticated here; the engine authenticated it.
        let publisher = crate::store::Id::from_bytes([7; 16]);
        let package =
            Package::new("made".into(), "Made".into(), b"\0asm\x01\0\0\0".to_vec(), [].into())
                .unwrap();
        let signed =
            crate::package::signature::testing::authenticate(&package, publisher, 10).unwrap();
        let directory = tempfile::tempdir().unwrap();
        let bundle = directory.path().join("made.pbapp");
        fs::write(&bundle, signed.to_bytes().unwrap()).unwrap();
        assert_eq!(
            registered_identity(&bundle).unwrap(),
            AppIdentity { publisher, app_id: "made".into() }
        );
        fs::write(&bundle, package.to_bytes().unwrap()).unwrap();
        assert!(registered_identity(&bundle).is_err(), "an unsigned bundle names no app");
    }
}
