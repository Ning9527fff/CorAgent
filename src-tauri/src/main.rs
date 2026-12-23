#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

#[cfg(feature = "desktop")]
fn main() {
    if ai_gent_lib::try_run_cli_from_env() {
        return;
    }
    ai_gent_lib::run();
}

#[cfg(not(feature = "desktop"))]
fn main() {
    eprintln!("AgentCrew 桌面主程序需要启用默认的 desktop 特性构建。");
    std::process::exit(1);
}
