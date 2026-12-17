fn main() {
    println!("cargo:rerun-if-changed=winbeautify.rc");
    println!("cargo:rerun-if-changed=winbeautify.manifest");
    println!("cargo:rerun-if-changed=icons/icon.ico");
    embed_resource::compile("winbeautify.rc", embed_resource::NONE)
        .manifest_required()
        .expect("failed to compile Windows icon and manifest resource");
}
