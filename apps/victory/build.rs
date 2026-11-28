//! victory.exe exports `D3D12SDKVersion` and `D3D12SDKPath` (main.rs): Windows'
//! Direct3D 12 reads them from the process's executable to load Microsoft's
//! newer runtime from `D3D12\` beside it. An executable exports nothing by
//! itself, so the linker is told to.
//!
//! Direct3D 12 reads `D3D12SDKVersion` when `d3d12.dll` is loaded. Imported the
//! usual way, it is loaded before `main` runs, so the version `main` sets from
//! the `D3D12` folder (or Windows' own, without one) came too late and every
//! start asked for 614. Loaded on its first use instead, it reads that version.
//!
//! On Windows the logo (`assets/logo.ico`) is also embedded in victory.exe as
//! its icon. If the file is missing or the resource compiler fails, the build
//! goes on without an icon and prints a warning.
fn main() {
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        println!("cargo:rustc-link-arg-bins=/EXPORT:D3D12SDKVersion,DATA");
        println!("cargo:rustc-link-arg-bins=/EXPORT:D3D12SDKPath,DATA");
        println!("cargo:rustc-link-arg-bins=/DELAYLOAD:d3d12.dll");
        println!("cargo:rustc-link-arg-bins=delayimp.lib");
    }

    embed_icon();
}

/// Embeds `assets/logo.ico` as the icon of the Windows executable.
fn embed_icon() {
    const ICON: &str = "assets/victory-logo.ico";

    // Rebuild when the logo appears, changes or disappears.
    println!("cargo:rerun-if-changed={ICON}");

    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    if !std::path::Path::new(ICON).exists() {
        println!("cargo:warning={ICON} not found: building victory.exe without an icon");
        return;
    }

    let mut res = winresource::WindowsResource::new();
    res.set_icon(ICON);
    if let Err(err) = res.compile() {
        println!("cargo:warning=could not embed {ICON}: {err}");
    }
}
