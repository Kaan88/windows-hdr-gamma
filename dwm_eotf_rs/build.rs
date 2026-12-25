use winresource::WindowsResource;

fn main() {
    WindowsResource::new()
        .set_manifest_file("manifest.xml")
        .set_icon("icons/on.ico")
        .set("ProductName", "Windows HDR Gamma")
        .set("FileDescription", "Windows HDR Gamma")
        .set("OriginalFilename", "windows-hdr-gamma.exe")
        .set("InternalName", "windows-hdr-gamma")
        .compile_for("windows-hdr-gamma")
        .unwrap();
}
