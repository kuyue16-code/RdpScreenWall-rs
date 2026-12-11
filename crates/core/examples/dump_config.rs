use rdp_wall_core::store;

fn main() {
    let store = store::resolve();
    println!(
        "目录：{}（来源：{}）",
        store.directory().display(),
        store.source()
    );
    let data = store.load();
    println!(
        "主机 {} 台，列数 {}",
        data.profiles.len(),
        data.settings.columns
    );
    for profile in &data.profiles {
        println!(
            "  {} | {} | 用户 {} | 密码 {}",
            profile.display_name(),
            profile.endpoint(),
            profile.username,
            if profile.password_unavailable {
                "不可解密"
            } else if profile.password.is_empty() {
                "空"
            } else {
                "已解密"
            }
        );
    }
}
