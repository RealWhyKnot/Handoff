use std::env;

fn main() {
    println!("cargo:rerun-if-env-changed=HANDOFF_VERSION");
    println!("cargo:rerun-if-changed=assets/logo.ico");
    println!("cargo:rerun-if-changed=build.rs");

    let version = env::var("HANDOFF_VERSION")
        .ok()
        .map(|value| value.trim().trim_start_matches('v').to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "dev".to_string());
    println!("cargo:rustc-env=HANDOFF_VERSION_STAMP={version}");

    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        embed_icon();
    }
}

#[cfg(windows)]
fn embed_icon() {
    let mut res = winresource::WindowsResource::new();
    res.set_icon("assets/logo.ico");
    res.set_manifest(concat!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n",
        "<assembly xmlns=\"urn:schemas-microsoft-com:asm.v1\" manifestVersion=\"1.0\">\n",
        "  <dependency>\n",
        "    <dependentAssembly>\n",
        "      <assemblyIdentity type=\"win32\" name=\"Microsoft.Windows.Common-Controls\" ",
        "version=\"6.0.0.0\" processorArchitecture=\"*\" ",
        "publicKeyToken=\"6595b64144ccf1df\" language=\"*\"/>\n",
        "    </dependentAssembly>\n",
        "  </dependency>\n",
        "</assembly>\n",
    ));
    if let Err(err) = res.compile() {
        println!("cargo:warning=could not embed the icon and manifest: {err}");
    }
}

#[cfg(not(windows))]
fn embed_icon() {}
