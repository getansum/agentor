fn main() -> Result<(), String> {
    #[cfg(windows)]
    {
        println!("cargo:rerun-if-changed=agentor.rc");
        println!("cargo:rerun-if-changed=agentor.ico");
        embed_resource::compile("agentor.rc", embed_resource::NONE)
            .manifest_required()
            .map_err(|error| format!("failed to embed the Windows application icon: {error:?}"))?;
    }
    // На macOS значок живёт в бандле `Contents/Resources/agentor.icns`,
    // а бандл собирается уже после линковки; здесь объявляем его зависимости.
    #[cfg(target_os = "macos")]
    {
        println!("cargo:rerun-if-changed=agentor.icns");
        println!("cargo:rerun-if-changed=Info.plist");
    }
    Ok(())
}
