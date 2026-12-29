fn main() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        let file = "src/desktop/macos/screenshot.m";
        println!("cargo:rerun-if-changed={file}");
        // cc otherwise targets the SDK version and Clang can fold away
        // @available(macOS 14, *), bypassing Quartz on older systems.
        const TARGET: &str = "MACOSX_DEPLOYMENT_TARGET";
        println!("cargo:rerun-if-env-changed={TARGET}");
        let mut build = cc::Build::new();
        if std::env::var_os(TARGET).is_none() {
            build.env(TARGET, "11.0");
        }
        build.flag("-fobjc-arc").flag("-fblocks");
        // Cargo runs the same build script for tests and normal builds. Only
        // the Rust unit tests link this second copy of the bridge.
        let fixture = "tests/fixtures/screencapturekit.m";
        println!("cargo:rerun-if-changed={fixture}");
        build
            .clone()
            .file(fixture)
            .cargo_metadata(false)
            .compile("deskdive_capture_fixture");
        let recorder = "src/recording/macos_recorder.m";
        println!("cargo:rerun-if-changed={recorder}");
        build.clone().file(recorder).compile("deskdive_recorder");
        let stream = "src/desktop/macos/observation_stream.m";
        println!("cargo:rerun-if-changed={stream}");
        build
            .clone()
            .file(stream)
            .compile("deskdive_observation_stream");
        let input = "src/overlay/macos/input.m";
        println!("cargo:rerun-if-changed={input}");
        build.clone().file(input).compile("deskdive_input");
        let ocr = "src/desktop/semantic/ocr_macos.m";
        println!("cargo:rerun-if-changed={ocr}");
        build.clone().file(ocr).compile("deskdive_ocr");
        build.file(file).compile("deskdive_capture");
        for framework in [
            "AVFoundation",
            "VideoToolbox",
            "Vision",
            "CoreMedia",
            "CoreVideo",
            "AudioToolbox",
            "CoreGraphics",
        ] {
            println!("cargo:rustc-link-lib=framework={framework}");
        }
        println!("cargo:rustc-link-lib=framework=Foundation");
        println!("cargo:rustc-link-arg=-fapple-link-rtlib");
        println!("cargo:rustc-link-arg=-Wl,-weak_framework,ScreenCaptureKit");
    }

    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows")
        && std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc")
    {
        embed_windows_version_info();
    }
}

fn embed_windows_version_info() {
    #[cfg(windows)]
    {
        use std::path::PathBuf;
        use std::process::Command;

        println!("cargo:rerun-if-changed=build.rs");

        let parse_part = |name: &str| -> u16 {
            std::env::var(name)
                .unwrap_or_else(|e| panic!("missing {name}: {e}"))
                .parse::<u16>()
                .unwrap_or_else(|e| panic!("invalid {name}: {e}"))
        };
        let major = parse_part("CARGO_PKG_VERSION_MAJOR");
        let minor = parse_part("CARGO_PKG_VERSION_MINOR");
        let patch = parse_part("CARGO_PKG_VERSION_PATCH");
        let num_ver = format!("{major},{minor},{patch},0");
        let str_ver = format!("{major}.{minor}.{patch}.0");

        let out_dir = PathBuf::from(std::env::var_os("OUT_DIR").expect("missing OUT_DIR"));
        let rc_path = out_dir.join("deskdive.rc");
        let res_path = out_dir.join("deskdive.res");

        let rc_source = format!(
            "1 VERSIONINFO\n\
FILEVERSION {num_ver}\n\
PRODUCTVERSION {num_ver}\n\
FILEFLAGSMASK 0x3fL\n\
FILEFLAGS 0x0L\n\
FILEOS 0x40004L\n\
FILETYPE 0x1L\n\
FILESUBTYPE 0x0L\n\
BEGIN\n\
  BLOCK \"StringFileInfo\"\n\
  BEGIN\n\
    BLOCK \"040904B0\"\n\
    BEGIN\n\
      VALUE \"FileDescription\", \"DeskDive\\0\"\n\
      VALUE \"FileVersion\", \"{str_ver}\\0\"\n\
      VALUE \"InternalName\", \"deskdive\\0\"\n\
      VALUE \"LegalCopyright\", \"DeskDive contributors (MIT OR Apache-2.0)\\0\"\n\
      VALUE \"OriginalFilename\", \"deskdive.exe\\0\"\n\
      VALUE \"ProductName\", \"DeskDive\\0\"\n\
      VALUE \"ProductVersion\", \"{str_ver}\\0\"\n\
    END\n\
  END\n\
  BLOCK \"VarFileInfo\"\n\
  BEGIN\n\
    VALUE \"Translation\", 0x0409, 1200\n\
  END\n\
END\n"
        );
        std::fs::write(&rc_path, rc_source)
            .unwrap_or_else(|e| panic!("failed to write {}: {e}", rc_path.display()));

        let target = std::env::var("TARGET").expect("missing TARGET");
        let mut cmd =
            cc::windows_registry::find(&target, "rc.exe").unwrap_or_else(|| Command::new("rc.exe"));
        let output = cmd
            .arg("/nologo")
            .arg("/fo")
            .arg(&res_path)
            .arg(&rc_path)
            .output()
            .unwrap_or_else(|e| panic!("failed to run rc.exe for {}: {e}", rc_path.display()));
        if !output.status.success() {
            panic!(
                "rc.exe failed with {}\nstdout:\n{}\nstderr:\n{}",
                output.status,
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }

        println!("cargo:rustc-link-arg-bin=deskdive={}", res_path.display());
    }
}
