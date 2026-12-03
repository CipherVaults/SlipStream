fn main() {
    slint_build::compile("ui/app.slint").expect("failed to compile Slint UI");
    #[cfg(windows)]
    {
        println!("cargo:rerun-if-changed=SlipStream.manifest");
        let mut res = winresource::WindowsResource::new();
        res.set_icon("icons/icon.ico");
        res.set_manifest_file("SlipStream.manifest");
        res.set("ProductName", "SlipStream");
        res.set("FileDescription", "SlipStream Download Manager");
        res.set("CompanyName", "CipherVaults");
        res.set("LegalCopyright", "Copyright (c) 2026 Mohamed Sayed");
        res.compile().expect("failed to compile Windows resources");
    }
}
