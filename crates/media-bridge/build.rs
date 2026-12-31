//! 构建脚本：找出 macOS helper 动态库并让主 crate 把它嵌进去。
//!
//! 为什么要有这一步：macOS 15.4 起 MediaRemote 只对「被授权」的进程返回数据，
//! 中间件必须借 `/usr/bin/perl` 的身份去读（原理见 `crates/media-bridge-mac-helper`）。
//! 那个 helper 是个 cdylib，需要在构建主二进制**之前**先建好，然后嵌进来 ——
//! 这样发布产物仍然是**单文件**，消费方（dsh-wallpaper-engine 等）不用改下载逻辑。
//!
//! 优先使用 MB_MAC_HELPER_DYLIB。原生构建直接读取构建依赖的动态库，
//! 交叉构建只在目标目录寻找独立编译的动态库，避免嵌入宿主架构的产物。

fn main() {
    // 本 crate 自己声明的 cfg（供 check-cfg 认知，避免 unexpected_cfgs 警告）
    println!("cargo:rustc-check-cfg=cfg(mac_helper_embedded)");
    println!("cargo:rerun-if-env-changed=MB_MAC_HELPER_DYLIB");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("macos") {
        return;
    }
    if let Some(path) = find_helper() {
        println!("cargo:rustc-env=MB_MAC_HELPER_DYLIB={}", path.display());
        println!("cargo:rustc-cfg=mac_helper_embedded");
        println!("cargo:rerun-if-changed={}", path.display());
    }
}

fn find_helper() -> Option<std::path::PathBuf> {
    use std::path::PathBuf;
    if let Ok(p) = std::env::var("MB_MAC_HELPER_DYLIB") {
        let p = PathBuf::from(p);
        if p.is_file() {
            return Some(p);
        }
    }
    if std::env::var_os("HOST") == std::env::var_os("TARGET") {
        // build.rs 可执行文件位于 <host-profile>/build/<package-hash>/。
        // 即使显式传了 --target，构建依赖也在宿主目录，不一定在 OUT_DIR 旁边。
        let exe = std::env::current_exe().ok()?;
        let profile = exe.ancestors().nth(3)?;
        let path = profile.join("deps/libmedia_bridge_mac_helper_host.dylib");
        return path.is_file().then_some(path);
    }

    // 交叉编译时只读取目标架构的独立 helper。缺失时保留直连回退。
    let out = PathBuf::from(std::env::var_os("OUT_DIR")?);
    let profile = out.ancestors().nth(3)?;
    let name = "libmedia_bridge_mac_helper.dylib";
    [profile.join(name), profile.join("deps").join(name)]
        .into_iter()
        .find(|path| path.is_file())
}
