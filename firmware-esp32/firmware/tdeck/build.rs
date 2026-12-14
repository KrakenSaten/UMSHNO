// Supplies the string `PROP_DEV_VERSION` reports.
// (No memory.x handling—the ESP32 linker script comes from esp-hal.)

fn main() {
    if std::env::var_os("CARGO_FEATURE_WIFI").is_some() {
        let map =
            std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap()).join("firmware.map");
        println!("cargo:rustc-link-arg=-Wl,-Map={}", map.display());
    }
    // `UMSH_FW_VERSION` wins when set: the release build passes the tag
    // explicitly, because creating a tag touches neither HEAD nor the
    // branch ref, so the `git describe` below would happily hand back a
    // cached pre-tag build. Otherwise ask Git, matching only firmware tags
    // so a future crate or app tag can never claim the firmware version.
    // Falls back to "unknown" outside a repo.
    println!("cargo:rerun-if-env-changed=UMSH_FW_VERSION");
    let describe = std::env::var("UMSH_FW_VERSION")
        .ok()
        .filter(|version| !version.is_empty())
        .or_else(|| {
            git_output(&[
                "describe", "--tags", "--match", "fw-*", "--always", "--dirty",
            ])
        })
        .unwrap_or_else(|| "unknown".to_string());
    println!("cargo:rustc-env=GIT_DESCRIBE={describe}");
    // `.git/HEAD` contains a stable `ref: ...` line on a normal branch; the
    // referenced file changes on commit, not HEAD itself. Ask Git for both
    // paths so revision strings cannot silently survive from a cached build.
    if let Some(path) = git_path("HEAD") {
        println!("cargo:rerun-if-changed={path}");
    }
    if let Some(reference) = git_output(&["symbolic-ref", "-q", "HEAD"])
        && let Some(path) = git_path(&reference)
    {
        println!("cargo:rerun-if-changed={path}");
    }
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=RIFT_UMSH_PROFILE");
    if std::env::var_os("CARGO_FEATURE_RIFT_UI").is_some() {
        rift::build();
    }
}

/// RIFT 2's presentation layer for a UMSHNO engine, from the pinned RIFT
/// sources in `firmware-esp32/vendor/rift`, built exactly as RIFT's
/// `examples/companion_radio/ui-rift2/umsh/README.md` says: every
/// `ui-rift2/R2*.cpp` but the MeshCore engine's model, the UMSHNO model and
/// host, and the C library functions they use.
mod rift {
    use std::path::{Path, PathBuf};
    use std::process::Command;

    /// What `RIFT_VERSION` says in RIFT 2's About.
    const VERSION: &str = "2.0.0-umshno";

    pub fn build() {
        let manifest = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap());
        let root = manifest.join("../../vendor/rift");
        let ui = root.join("examples/companion_radio/ui-rift2");
        let kit = ui.join("umsh");
        if !kit.join("r2_umsh_abi.h").exists() {
            panic!(
                "RIFT's sources are missing from {}: run `git submodule update --init firmware-esp32/vendor/rift`",
                root.display()
            );
        }
        // The ABI version the pinned header declares, which `rift_abi.rs`
        // is held to at compile time: two halves that disagree do not link.
        let header = std::fs::read_to_string(kit.join("r2_umsh_abi.h")).unwrap();
        let version = header
            .lines()
            .find_map(|line| line.trim().strip_prefix("#define R2U_ABI_VERSION"))
            .map(|rest| rest.trim().trim_end_matches(['u', 'U']).to_string())
            .filter(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
            .expect("r2_umsh_abi.h declares no R2U_ABI_VERSION");
        println!("cargo:rustc-env=R2U_ABI_VERSION={version}");
        println!(
            "cargo:rerun-if-changed={}",
            kit.join("r2_umsh_abi.h").display()
        );
        println!("cargo:rerun-if-changed={}", ui.display());
        println!("cargo:rerun-if-changed={}", kit.display());
        println!("cargo:rerun-if-changed={}", kit.join("shim").display());
        println!("cargo:rerun-if-env-changed=RIFT_CXX");
        println!("cargo:rerun-if-env-changed=RIFT_CC");
        println!("cargo:rerun-if-env-changed=RIFT_AR");
        let cxx = tool("RIFT_CXX", "xtensa-esp32s3-elf-g++");
        let cc = tool("RIFT_CC", "xtensa-esp32s3-elf-gcc");
        let ar = tool("RIFT_AR", "xtensa-esp32s3-elf-ar");

        let mut sources: Vec<PathBuf> = std::fs::read_dir(&ui)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| {
                let name = path.file_name().unwrap().to_string_lossy();
                name.starts_with("R2") && name.ends_with(".cpp") && name != "R2ModelDevice.cpp"
            })
            .collect();
        sources.sort();
        sources.push(kit.join("R2ModelUmsh.cpp"));
        sources.push(kit.join("R2HostUmsh.cpp"));
        for source in &sources {
            println!("cargo:rerun-if-changed={}", source.display());
        }

        let mut screens = cc::Build::new();
        screens
            .cpp(true)
            .no_default_flags(true)
            .cargo_warnings(false)
            .compiler(&cxx)
            .archiver(&ar)
            .files(&sources)
            .include(kit.join("shim"))
            .include(&ui)
            // Last, and only for the header-only `helpers/UTF8Helpers.h`.
            .include(root.join("src"));
        for flag in [
            "-std=gnu++17",
            "-Os",
            "-mlongcalls",
            "-fno-exceptions",
            "-fno-rtti",
            "-fno-threadsafe-statics",
            "-fno-use-cxa-atexit",
            "-ffunction-sections",
            "-fdata-sections",
            "-DRIFT_UMSH",
            "-DMAX_GROUP_CHANNELS=40",
        ] {
            screens.flag(flag);
        }
        screens.flag(format!("-DRIFT_VERSION=\"{VERSION}\""));
        screens.compile("r2umsh");

        let libc = kit.join("r2_libc.c");
        println!("cargo:rerun-if-changed={}", libc.display());
        let mut c = cc::Build::new();
        c.no_default_flags(true)
            .cargo_warnings(false)
            .compiler(&cc)
            .archiver(&ar)
            .file(&libc);
        for flag in [
            "-std=c11",
            "-Os",
            "-mlongcalls",
            "-ffunction-sections",
            "-fdata-sections",
            "-fno-builtin",
            "-fno-tree-loop-distribute-patterns",
        ] {
            c.flag(flag);
        }
        c.compile("r2libc");

        // Nothing in a Rust image runs static constructors or C++ start-up.
        let out = PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
        forbid_startup(
            &tool("RIFT_NM", "xtensa-esp32s3-elf-nm"),
            &out.join("libr2umsh.a"),
        );
    }

    fn tool(variable: &str, default: &str) -> String {
        std::env::var(variable).unwrap_or_else(|_| default.to_string())
    }

    fn forbid_startup(nm: &str, archive: &Path) {
        let output = Command::new(nm)
            .arg(archive)
            .output()
            .unwrap_or_else(|e| panic!("running {nm}: {e}"));
        assert!(
            output.status.success(),
            "{nm} failed on {}",
            archive.display()
        );
        let symbols = String::from_utf8_lossy(&output.stdout);
        let found: Vec<&str> = symbols
            .lines()
            .filter(|line| {
                ["_GLOBAL__sub_I", "__cxa_guard", "__cxa_atexit"]
                    .iter()
                    .any(|name| line.contains(name))
            })
            .collect();
        assert!(
            found.is_empty(),
            "RIFT 2 needs C++ start-up support this image does not have: {found:?}"
        );
    }
}

fn git_path(name: &str) -> Option<String> {
    git_output(&["rev-parse", "--git-path", name])
}

fn git_output(args: &[&str]) -> Option<String> {
    let output = std::process::Command::new("git").args(args).output().ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
}
