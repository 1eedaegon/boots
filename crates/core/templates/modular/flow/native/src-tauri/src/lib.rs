#[tauri::command]
fn project_info() -> &'static str {
    "{{project_name}} {{component}}"
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .invoke_handler(tauri::generate_handler![project_info])
        .run(tauri::generate_context!())
        .expect("failed to run Tauri application");
}

#[cfg(test)]
mod tests {
    use super::project_info;

    #[test]
    fn exposes_the_application_name_and_role() {
        assert_eq!(project_info(), "{{project_name}} {{component}}");
    }
}
