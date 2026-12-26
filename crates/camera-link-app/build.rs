//! Writes the app icon (the Camera lens mark) at build time. The PNG is
//! embedded as base64 so no binary file needs to be committed; cargo-packager
//! needs icons/icon.png for AppImage/NSIS/DMG packaging.

use std::io::Write;
use std::path::Path;

const ICON_PNG_BASE64: &str = concat!(
    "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",
);

fn main() {
    let icon = Path::new("icons/icon.png");
    let ico = Path::new("icons/icon.ico");
    if let Some(parent) = icon.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(bytes) = base64_decode(ICON_PNG_BASE64) {
        if let Ok(mut file) = std::fs::File::create(icon) {
            let _ = file.write_all(&bytes);
        }
        if let Ok(mut file) = std::fs::File::create(ico) {
            let ico_bytes = wrap_png_as_ico(&bytes);
            let _ = file.write_all(&ico_bytes);
        }
    }
    #[cfg(windows)]
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("icons/icon.ico");
        if let Err(err) = res.compile() {
            println!("cargo:warning=Could not embed Windows icon resource: {err}");
        }
    }
    build_virtual_camera();
}

/// Wraps a PNG image inside a single-entry Windows `.ico` container.
fn wrap_png_as_ico(png: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(22 + png.len());
    // ICONDIR: reserved=0, type=1 (ICO), count=1
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    // ICONDIRENTRY: width=0 (256+), height=0 (256+), colors=0, reserved=0,
    // planes=1, bpp=32, size, offset=22
    out.push(0);
    out.push(0);
    out.push(0);
    out.push(0);
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&32u16.to_le_bytes());
    out.extend_from_slice(&(png.len() as u32).to_le_bytes());
    out.extend_from_slice(&22u32.to_le_bytes());
    out.extend_from_slice(png);
    out
}

fn base64_decode(input: &str) -> Result<Vec<u8>, ()> {
    fn value(byte: u8) -> Result<u32, ()> {
        match byte {
            b'A'..=b'Z' => Ok((byte - b'A') as u32),
            b'a'..=b'z' => Ok((byte - b'a' + 26) as u32),
            b'0'..=b'9' => Ok((byte - b'0' + 52) as u32),
            b'+' => Ok(62),
            b'/' => Ok(63),
            _ => Err(()),
        }
    }
    let bytes: Vec<u8> = input.bytes().filter(|b| *b != b'=').collect();
    let mut out = Vec::with_capacity(bytes.len() * 3 / 4);
    for chunk in bytes.chunks(4) {
        let mut acc = 0u32;
        for (i, &byte) in chunk.iter().enumerate() {
            acc |= value(byte)? << (18 - 6 * i);
        }
        out.push((acc >> 16) as u8);
        if chunk.len() > 2 {
            out.push((acc >> 8) as u8);
        }
        if chunk.len() > 3 {
            out.push(acc as u8);
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------------
// Windows virtual webcam (DirectShow filter DLL)
//
// On Windows/MSVC targets this compiles the vendored C++ sources in
// crates/virtual-camera-windows into camera_link_vcam.dll inside
// OUT_DIR and exports its path as CAMERA_LINK_VCAM_DLL so the app can
// embed it with include_bytes!(env!("CAMERA_LINK_VCAM_DLL")). On every
// other target the variable points at an empty placeholder file so the
// include_bytes! still compiles; the app only uses the bytes on
// Windows.
// ---------------------------------------------------------------------

fn build_virtual_camera() {
    use std::path::PathBuf;

    let out_dir = PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR is set by cargo"));
    let dll = out_dir.join("camera_link_vcam.dll");
    let manifest_dir =
        PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR is set"));
    let vcam_dir = manifest_dir.join("..").join("virtual-camera-windows");
    // The C++ sources live outside this package, so cargo would not
    // otherwise rerun this script when they change.
    println!("cargo:rerun-if-changed={}", vcam_dir.display());

    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    // TEMPORARY diagnostic: surface DLL build failures as a
    // compile_error! so the CI annotation carries the real MSVC
    // error. Remove once Windows CI is green.
    let diag = manifest_dir.join("src").join("vcam_diag.rs");
    let _ = std::fs::write(&diag, "// Temporary CI diagnostic placeholder.\n");
    if target_os == "windows" {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            build_virtual_camera_dll(&vcam_dir, &out_dir, &dll);
        }));
        if let Err(payload) = result {
            let message = if let Some(text) = payload.downcast_ref::<&str>() {
                (*text).to_string()
            } else if let Some(text) = payload.downcast_ref::<String>() {
                text.clone()
            } else {
                "unknown panic".to_string()
            };
            let escaped: String = message
                .chars()
                .take(1800)
                .map(|c| match c {
                    '"' | '\\' | '\n' | '\r' => '|',
                    other => other,
                })
                .collect();
            let _ = std::fs::write(
                &diag,
                format!("compile_error!(\"VCAM_DIAG: {escaped}\");\n"),
            );
            write_placeholder(&dll);
        }
    } else {
        write_placeholder(&dll);
    }
    println!("cargo:rustc-env=CAMERA_LINK_VCAM_DLL={}", dll.display());
}

fn write_placeholder(dll: &Path) {
    let already_empty = std::fs::metadata(dll)
        .map(|m| m.len() == 0)
        .unwrap_or(false);
    if !already_empty {
        std::fs::write(dll, []).expect("write virtual webcam placeholder");
    }
}

/// Cross-compiling to Windows from a non-Windows host: the `cc`
/// build-dependency is only present on Windows hosts, so there is no
/// MSVC to invoke. Emit the placeholder (the app will report the
/// virtual webcam as unavailable) instead of failing the build.
/// Native Windows builds, which is what CI does, compile the real DLL.
#[cfg(not(windows))]
fn build_virtual_camera_dll(_vcam_dir: &Path, _out_dir: &Path, dll: &Path) {
    println!(
        "cargo:warning=Cross-compiling to Windows from a non-Windows host: \
         camera_link_vcam.dll will be an empty placeholder. \
         Build on Windows to embed the real virtual webcam DLL."
    );
    write_placeholder(dll);
}

/// Compiles camera_link_vcam.dll with MSVC: the `cc` crate builds
/// the C++ sources into a static library (compiler discovery,
/// INCLUDE/LIB environment, architecture and CRT selection), then
/// link.exe links the DLL with the .def exports.
#[cfg(windows)]
fn build_virtual_camera_dll(vcam_dir: &Path, out_dir: &Path, dll: &Path) {
    use std::path::PathBuf;
    use std::process::Command;

    let target = std::env::var("TARGET").unwrap_or_default();
    if !target.contains("msvc") {
        panic!(
            "camera_link_vcam.dll requires an MSVC target (got {target}); \
             build with e.g. x86_64-pc-windows-msvc or aarch64-pc-windows-msvc"
        );
    }
    let release = std::env::var("PROFILE").as_deref() != Ok("debug");

    let src_dir = vcam_dir.join("src");
    // Explicit source list, mirroring the upstream softcam projects:
    // the filter/sender translation unit, softcamcore, and the
    // Microsoft DirectShow Base Classes.
    let sources: Vec<PathBuf> = [
        "camera_link_vcam.cpp",
        "softcamcore/DShowSoftcam.cpp",
        "softcamcore/FrameBuffer.cpp",
        "softcamcore/Misc.cpp",
        "softcamcore/SenderAPI.cpp",
        "softcamcore/Watchdog.cpp",
        "baseclasses/amfilter.cpp",
        "baseclasses/amvideo.cpp",
        "baseclasses/combase.cpp",
        "baseclasses/dllentry.cpp",
        "baseclasses/dllsetup.cpp",
        "baseclasses/mtype.cpp",
        "baseclasses/source.cpp",
        "baseclasses/winutil.cpp",
        "baseclasses/wxdebug.cpp",
        "baseclasses/wxlist.cpp",
        "baseclasses/wxutil.cpp",
    ]
    .iter()
    .map(|rel| src_dir.join(rel))
    .collect();
    for source in &sources {
        assert!(
            source.is_file(),
            "virtual webcam source missing: {}",
            source.display()
        );
    }
    let def_file = src_dir.join("camera_link_vcam.def");

    // Compile through the cc crate (it owns compiler discovery,
    // INCLUDE/LIB environment, architecture and CRT selection), then
    // link the DLL with link.exe. A single hand-rolled cl.exe /LD
    // invocation failed on the Windows CI runners; this split is the
    // pattern cc is designed for, plus one explicit link step.
    let mut cc_build = cc::Build::new();
    cc_build
        .cpp(true)
        // Upstream builds these sources at /W3; cc's default -Wall
        // for MSVC turns the pre-C++17 Base Classes into a wall of
        // diagnostics. Keep the vendored code quiet.
        .warnings(false)
        .files(&sources)
        .include(&src_dir)
        .include(src_dir.join("baseclasses"))
        // No /std or /permissive-: the vendored DirectShow Base
        // Classes are pre-C++17 code and upstream builds them with
        // the compiler default standard and conformance off.
        .flag("/EHsc")
        .define("WIN32", None)
        .define("_WINDOWS", None)
        .define("_USRDLL", None)
        .define("UNICODE", None)
        .define("_UNICODE", None)
        .define("_CRT_SECURE_NO_WARNINGS", None);
    if release {
        cc_build.define("NDEBUG", None);
    } else {
        cc_build.define("_DEBUG", None);
    }
    // Capture the compiler (for link.exe location and environment)
    // before compiling.
    let compiler = cc_build.get_compiler();
    // Deliberately NOT cc_build.compile(): that emits
    // cargo:rustc-link-lib for the static library, and rustc links
    // MSVC native static libraries with /WHOLEARCHIVE, which would
    // pull every DirectShow object into the app/test binaries and
    // fail their link with unresolved strmiids/COM symbols. The
    // archive is only an intermediate for the DLL link below; the
    // app embeds the finished DLL and must not link the objects.
    let objects = match cc_build.try_compile_intermediates() {
        Ok(objects) => objects,
        Err(err) => {
            let message = err.to_string();
            let detail: Vec<&str> = message.lines().take(20).collect();
            panic!(
                "compiling virtual webcam C++ sources failed\n::error::vcam compile: {}",
                detail.join(" | ")
            );
        }
    };
    let static_lib = cc_build.create_archive("camera_link_vcam_static", &objects);
    // On MSVC create_archive returns the lib<name>.a path and places
    // <name>.lib next to it; link.exe wants the .lib copy.
    let static_lib = {
        let lib_copy = out_dir.join("camera_link_vcam_static.lib");
        if lib_copy.is_file() {
            lib_copy
        } else {
            static_lib
        }
    };
    assert!(
        static_lib.is_file(),
        "virtual webcam static library missing: {}",
        static_lib.display()
    );

    let linker = compiler
        .path()
        .parent()
        .map(|dir| dir.join("link.exe"))
        .filter(|path| path.is_file())
        .unwrap_or_else(|| PathBuf::from("link.exe"));
    let mut cmd = Command::new(&linker);
    for (key, value) in compiler.get_envs() {
        cmd.env(key, value);
    }
    cmd.arg("/NOLOGO")
        .arg("/DLL")
        .arg(format!("/DEF:{}", def_file.display()))
        .arg(format!("/OUT:{}", dll.display()))
        .arg(format!(
            "/IMPLIB:{}",
            out_dir.join("camera_link_vcam.lib").display()
        ));
    // Pin the machine type so a compiler for the wrong architecture
    // fails loudly instead of embedding an unloadable DLL.
    match std::env::var("CARGO_CFG_TARGET_ARCH").as_deref() {
        Ok("x86_64") => {
            cmd.arg("/MACHINE:X64");
        }
        Ok("aarch64") => {
            cmd.arg("/MACHINE:ARM64");
        }
        Ok("x86") => {
            cmd.arg("/MACHINE:X86");
        }
        _ => {}
    }
    if release {
        cmd.args(["/OPT:REF", "/OPT:ICF"]);
    }
    cmd.arg(&static_lib);
    // strmiids/winmm/ole32/oleaut32/uuid/advapi32/user32/gdi32 cover
    // the DirectShow, COM, multimedia-timer and registry calls;
    // kernel32/shell32 are the remaining upstream defaults. The CRT
    // import library is recorded in the objects by cc's /MD or /MDd.
    // The full upstream softcam AdditionalDependencies list plus
    // strmiids: the Base Classes reference comdlg32/winspool/odbc32
    // entry points even though this filter never calls them.
    cmd.args([
        "strmiids.lib",
        "winmm.lib",
        "ole32.lib",
        "oleaut32.lib",
        "uuid.lib",
        "advapi32.lib",
        "user32.lib",
        "gdi32.lib",
        "kernel32.lib",
        "shell32.lib",
        "winspool.lib",
        "comdlg32.lib",
        "odbc32.lib",
        "odbccp32.lib",
    ]);

    let output = cmd
        .output()
        .unwrap_or_else(|err| panic!("failed to run MSVC linker {linker:?}: {err}"));
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !output.status.success() {
        let detail: Vec<&str> = stdout.lines().chain(stderr.lines()).take(20).collect();
        panic!(
            "linking camera_link_vcam.dll failed ({})\n::error::vcam link: {}",
            output.status,
            detail.join(" | ")
        );
    }
    let dll_len = std::fs::metadata(dll).map(|m| m.len()).unwrap_or(0);
    assert!(dll_len > 0, "camera_link_vcam.dll was not produced");
}
