//! Gives the Windows executable its icon, version information and manifest. Also when built on another system, which
//! needs llvm-rc.

use std::env;

/// Per-monitor DPI awareness, themed dialogs, paths longer than 260 characters and UTF-8 as the code page.
const MANIFEST: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <dependency>
    <dependentAssembly>
      <assemblyIdentity type="win32" name="Microsoft.Windows.Common-Controls" version="6.0.0.0" processorArchitecture="*" publicKeyToken="6595b64144ccf1df" language="*"/>
    </dependentAssembly>
  </dependency>
  <trustInfo xmlns="urn:schemas-microsoft-com:asm.v3">
    <security>
      <requestedPrivileges>
        <requestedExecutionLevel level="asInvoker" uiAccess="false"/>
      </requestedPrivileges>
    </security>
  </trustInfo>
  <compatibility xmlns="urn:schemas-microsoft-com:compatibility.v1">
    <application>
      <supportedOS Id="{8e0f7a12-bfb3-4fe8-b9a5-48fd50a15a9a}"/>
    </application>
  </compatibility>
  <application xmlns="urn:schemas-microsoft-com:asm.v3">
    <windowsSettings>
      <dpiAware xmlns="http://schemas.microsoft.com/SMI/2005/WindowsSettings">true/pm</dpiAware>
      <dpiAwareness xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">PerMonitorV2, PerMonitor</dpiAwareness>
      <longPathAware xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">true</longPathAware>
      <activeCodePage xmlns="http://schemas.microsoft.com/SMI/2019/WindowsSettings">UTF-8</activeCodePage>
    </windowsSettings>
  </application>
</assembly>
"#;

fn main() {
    const ICON: &str = "src/ZawSQL/zawsql.ico";
    println!("cargo::rerun-if-env-changed=ZAWSQL_VERSION");
    println!("cargo::rerun-if-changed=build.rs");
    println!("cargo::rerun-if-changed={ICON}");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    // The version a release is tagged with, see src/updater.rs.
    let version = env::var("ZAWSQL_VERSION").ok().filter(|v| !v.is_empty());
    let version = version.unwrap_or_else(|| env::var("CARGO_PKG_VERSION").unwrap_or_default());
    let numbers = version.split(['-', '+']).next().unwrap_or_default();
    // Four numbers of 16 bits each.
    let number =
        numbers.split('.').chain(std::iter::repeat("0")).take(4).fold(0u64, |n, part| (n << 16) | u64::from(part.parse::<u16>().unwrap_or(0)));

    let mut resource = winresource::WindowsResource::new();
    resource
        .set_icon_with_id(ICON, "1") // loaded by src/window/desktop.rs
        .set_manifest(MANIFEST)
        .set("ProductName", "ZawSQL")
        .set("FileDescription", "ZawSQL")
        .set("InternalName", "ZawSQL")
        .set("OriginalFilename", "ZawSQL.exe")
        .set("ProductVersion", &version)
        .set("FileVersion", &version)
        .set_version_info(winresource::VersionInfo::PRODUCTVERSION, number)
        .set_version_info(winresource::VersionInfo::FILEVERSION, number);
    if let Err(e) = resource.compile() {
        println!("cargo::error=The Windows resources can't be built: {e}");
    }
}
