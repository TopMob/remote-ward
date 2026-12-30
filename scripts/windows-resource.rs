use std::{env, fs, path::PathBuf, process::Command};

fn main() {
    println!("cargo:rerun-if-changed=../client-app/app.ico");
    println!("cargo:rerun-if-changed=../../scripts/windows-resource.rc");
    println!("cargo:rerun-if-changed=../../scripts/app.manifest");
    let bin = env!("CARGO_PKG_NAME");
    let description = match bin {
        "client-app" => "Remote Ward",
        "host-server" => "Remote Ward Host",
        "remote-ward-service" => "Remote Ward Service",
        _ => panic!("missing Windows description for {bin}"),
    };
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let res = out.join("app.res");
    let source = out.join("app.rc");
    let resource = include_str!("windows-resource.rc")
        .replace("@DESCRIPTION@", description)
        .replace("@BIN@", bin)
        .replace("@VERSION@", env!("CARGO_PKG_VERSION"))
        .replace(
            "@NUMERIC_VERSION@",
            concat!(
                env!("CARGO_PKG_VERSION_MAJOR"),
                ",",
                env!("CARGO_PKG_VERSION_MINOR"),
                ",",
                env!("CARGO_PKG_VERSION_PATCH"),
                ",0"
            ),
        );
    fs::write(&source, resource).expect("Failed to write Windows resources");
    let sdk = PathBuf::from(env::var_os("ProgramFiles(x86)").unwrap()).join("Windows Kits/10/bin");
    let rc = fs::read_dir(sdk)
        .into_iter()
        .flatten()
        .flatten()
        .map(|dir| dir.path().join("x64/rc.exe"))
        .filter(|path| path.is_file())
        .max()
        .unwrap_or_else(|| "rc.exe".into());
    let status = Command::new(rc)
        .args([
            "/nologo",
            "/i",
            "../client-app",
            "/i",
            "../../scripts",
            "/fo",
        ])
        .arg(&res)
        .arg(source)
        .status()
        .expect("Windows SDK resource compiler (rc.exe) required");
    assert!(status.success(), "Failed to compile Windows resources");
    println!("cargo:rustc-link-arg-bin={bin}={}", res.display());
}
