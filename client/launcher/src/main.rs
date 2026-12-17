#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    // Помощник самообновления: свежий exe подменяет файл и перезапускает
    // лаунчер. В окно он не превращается — выходим сразу.
    if laminara::handle_update_handover() {
        return;
    }
    laminara::run();
}
