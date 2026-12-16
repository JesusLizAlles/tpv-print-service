// En Windows, los .exe llevan el icono y los datos de versión (los que se ven en Propiedades →
// Detalles y en «Aplicaciones instaladas»). El recurso se genera aquí con la versión de Cargo.toml.

fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    println!("cargo::rerun-if-changed=assets/tpvprint.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let env = |k: &str| std::env::var(k).unwrap_or_default();
    let (major, minor, patch) =
        (env("CARGO_PKG_VERSION_MAJOR"), env("CARGO_PKG_VERSION_MINOR"), env("CARGO_PKG_VERSION_PATCH"));
    let version = env("CARGO_PKG_VERSION");
    let icon = std::path::Path::new(&env("CARGO_MANIFEST_DIR")).join("assets").join("tpvprint.ico");
    let icon = icon.display().to_string().replace('\\', "\\\\");
    // 0x0C0A = español (España), 1200 = Unicode
    let rc = format!(
        r#"1 ICON "{icon}"
1 VERSIONINFO
FILEVERSION {major},{minor},{patch},0
PRODUCTVERSION {major},{minor},{patch},0
FILEFLAGSMASK 0x3f
FILEFLAGS 0x0
FILEOS 0x40004
FILETYPE 0x1
FILESUBTYPE 0x0
BEGIN
  BLOCK "StringFileInfo"
  BEGIN
    BLOCK "0c0a04b0"
    BEGIN
      VALUE "CompanyName", "Set Hotels"
      VALUE "FileDescription", "TPV Print Service"
      VALUE "FileVersion", "{version}"
      VALUE "ProductName", "TPV Print Service"
      VALUE "ProductVersion", "{version}"
      VALUE "LegalCopyright", "MIT"
    END
  END
  BLOCK "VarFileInfo"
  BEGIN
    VALUE "Translation", 0x0c0a, 1200
  END
END
"#
    );
    let out = std::path::Path::new(&env("OUT_DIR")).join("tpvprint.rc");
    std::fs::write(&out, rc).expect("tpvprint.rc");
    embed_resource::compile(&out, embed_resource::NONE)
        .manifest_optional()
        .expect("recursos de Windows (icono y versión)");
}
