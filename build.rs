use std::{
    env,
    error::Error,
    fs,
    path::{Path, PathBuf},
    process::Command,
};

fn main() -> Result<(), Box<dyn Error>> {
    assert_eq!(
        env::var("CARGO_CFG_TARGET_OS").as_deref(),
        Ok("macos"),
        "{} requires macOS",
        env!("CARGO_PKG_NAME")
    );

    build_ldac()?;
    build_hal()?;

    println!("cargo:rerun-if-changed=Info.plist");
    let manifest =
        env::var_os("CARGO_MANIFEST_DIR").ok_or("Cargo did not set CARGO_MANIFEST_DIR")?;
    let plist = PathBuf::from(manifest).join("Info.plist");
    for arg in [
        "-Xlinker",
        "-sectcreate",
        "-Xlinker",
        "__TEXT",
        "-Xlinker",
        "__info_plist",
        "-Xlinker",
        plist.to_str().ok_or("Info.plist path is not valid UTF-8")?,
    ] {
        println!("cargo:rustc-link-arg-bin={}={arg}", env!("CARGO_PKG_NAME"));
    }
    Ok(())
}

fn build_hal() -> Result<(), Box<dyn Error>> {
    println!("cargo:rerun-if-changed=driver");
    println!("cargo:rerun-if-changed=scripts/build-hal.sh");
    println!("cargo:rerun-if-changed=src/hal_protocol.rs");
    let status = Command::new("bash").arg("scripts/build-hal.sh").status()?;
    assert!(status.success(), "build the Core Audio HAL driver");
    Ok(())
}

fn build_ldac() -> Result<(), Box<dyn Error>> {
    const LIBLDAC: &str = "vendor/libldac";
    const FIXED_PRESETS_PATCH: &str = "vendor/libldac-fixed-presets.patch";

    println!("cargo:rerun-if-changed={LIBLDAC}");
    println!("cargo:rerun-if-changed={FIXED_PRESETS_PATCH}");

    let upstream = Path::new(LIBLDAC);
    let source = upstream.join("src");
    let out = PathBuf::from(env::var_os("OUT_DIR").ok_or("Cargo did not set OUT_DIR")?);
    let unit = out.join("ldacBT.c");
    let api = out.join("ldacBT_api.c");
    assert!(
        source.join("ldacBT.c").is_file(),
        "initialize libldac with `git submodule update --init -- vendor/libldac`"
    );
    // ldacBT.c includes ldacBT_api.c from its own directory before searching the
    // upstream include path. Keep the submodule checkout clean.
    fs::copy(source.join("ldacBT.c"), &unit)
        .map_err(|error| format!("copy libldac encoder translation unit: {error}"))?;
    fs::copy(source.join("ldacBT_api.c"), &api)
        .map_err(|error| format!("copy libldac encoder API source: {error}"))?;
    let status = Command::new("patch")
        .args(["-s", "-f", "-F", "0", "-i", FIXED_PRESETS_PATCH])
        .arg(&api)
        .status()
        .map_err(|error| format!("run patch for libldac fixed presets: {error}"))?;
    assert!(status.success(), "apply libldac fixed presets patch");

    cc::Build::new()
        .include(upstream.join("inc"))
        .include(upstream.join("abr/inc"))
        .include(&source)
        .file(source.join("ldaclib.c"))
        .file(unit)
        .file(upstream.join("abr/src/ldacBT_abr.c"))
        .warnings(false)
        .opt_level(2)
        .compile("ldac_encoder");
    Ok(())
}
