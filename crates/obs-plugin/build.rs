//! Links libobs when the `obs` feature is on. CI points OBS_LIB_DIR at the
//! directory containing libobs (obs.lib / libobs.so / libobs.dylib) for the
//! target OBS version and may set OBS_API_VER (e.g. "31.0.0").

fn main() {
    println!("cargo:rerun-if-env-changed=OBS_LIB_DIR");
    println!("cargo:rerun-if-env-changed=OBS_API_VER");
    let packed = std::env::var("OBS_API_VER")
        .ok()
        .and_then(|version| {
            let mut parts = version.split('.').map(|part| part.parse::<u32>().ok());
            let major = parts.next()??;
            let minor = parts.next().flatten().unwrap_or(0);
            let patch = parts.next().flatten().unwrap_or(0);
            Some((major << 24) | (minor << 16) | patch)
        })
        .unwrap_or(30 << 24);
    println!("cargo:rustc-env=OBS_API_VER_PACKED={packed}");

    if std::env::var_os("CARGO_FEATURE_OBS").is_some() {
        // Only link libobs when CI provides it via OBS_LIB_DIR
        // (Windows/Linux). On macOS there is no libobs to link: the
        // workflow builds with -undefined dynamic_lookup and libobs
        // symbols resolve from the OBS process at load time, so an
        // unconditional -lobs fails the link ("library 'obs' not found").
        if let Ok(dir) = std::env::var("OBS_LIB_DIR") {
            println!("cargo:rustc-link-search=native={dir}");
            println!("cargo:rustc-link-lib=obs");
        }
    }
}
