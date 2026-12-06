fn main() {
    slint_build::compile("ui/app.slint").unwrap();
    println!("cargo:rerun-if-changed=assets");
    println!("cargo:rerun-if-changed=src");
    // a number that grows with every build: a newer ShadowStep.exe replaces an older running one by itself
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    println!("cargo:rustc-env=SS_BUILD={}", secs);
    // put the logo on shadowstep.exe itself (a failure here only means the exe keeps a plain icon)
    #[cfg(windows)]
    {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("assets/shadowstep.ico");
        if let Err(e) = res.compile() {
            println!("cargo:warning=could not embed the exe icon: {e}");
        }
    }
}
