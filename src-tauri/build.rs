fn main() {
    tauri_build::try_build(
        tauri_build::Attributes::new().plugin(
            "ble-peripheral",
            tauri_build::InlinedPlugin::new().commands(&["start", "stop", "notify"]),
        ),
    )
    .unwrap()
}