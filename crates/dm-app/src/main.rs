// No console window behind the app in release builds.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use dm_app::manager::{Manager, NewDownload, View};
use std::sync::Arc;
use tauri::{Manager as _, RunEvent, State, WindowEvent};

type Queue = Arc<Manager>;

#[tauri::command]
fn state(q: State<'_, Queue>) -> View {
    q.view()
}

#[tauri::command]
fn add(q: State<'_, Queue>, download: NewDownload) -> Result<u64, String> {
    q.add(download)
}

#[tauri::command]
fn pause(q: State<'_, Queue>, id: u64) {
    q.pause(id)
}

#[tauri::command]
fn resume(q: State<'_, Queue>, id: u64) {
    q.resume(id)
}

#[tauri::command]
fn pause_all(q: State<'_, Queue>) {
    q.pause_all()
}

#[tauri::command]
fn resume_all(q: State<'_, Queue>) {
    q.resume_all()
}

#[tauri::command]
fn remove(q: State<'_, Queue>, id: u64) {
    q.remove(id)
}

#[tauri::command]
fn clear_done(q: State<'_, Queue>) {
    q.clear_done()
}

#[tauri::command]
fn set_network(q: State<'_, Queue>, name: String, on: bool) {
    q.set_network(&name, on)
}

#[tauri::command]
fn set_max_active(q: State<'_, Queue>, n: usize) {
    q.set_max_active(n)
}

#[tauri::command]
fn reset_usage(q: State<'_, Queue>) {
    q.reset_usage()
}

/// Show a download in Explorer: the file selected when it's finished, else its folder.
#[tauri::command]
fn reveal(q: State<'_, Queue>, id: u64) -> Result<(), String> {
    let (path, exists) = q.location(id).ok_or("No such download")?;
    let mut cmd = std::process::Command::new("explorer");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        if exists {
            cmd.raw_arg(format!("/select,\"{}\"", path.display()));
        } else if let Some(dir) = path.parent() {
            cmd.raw_arg(format!("\"{}\"", dir.display()));
        }
    }
    #[cfg(not(windows))]
    {
        let _ = exists;
        cmd.arg(path.parent().unwrap_or(&path));
    }
    cmd.spawn().map(|_| ()).map_err(|e| format!("Couldn't open Explorer: {e}"))
}

fn main() {
    // Downloads run on their own runtime, which lives as long as the process.
    let rt: &'static tokio::runtime::Runtime = Box::leak(Box::new(
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .thread_name("dm-download")
            .build()
            .expect("tokio runtime"),
    ));

    let app = tauri::Builder::default()
        .setup(move |app| {
            let folder = app.path().download_dir().unwrap_or_else(|_| std::env::temp_dir());
            let store = app.path().app_local_data_dir().ok().map(|d| d.join("queue.json"));
            let q = Manager::new(rt.handle().clone(), Arc::new(dm_core::discover), store, folder, Default::default());
            app.manage(q);
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            state,
            add,
            pause,
            resume,
            pause_all,
            resume_all,
            remove,
            clear_done,
            set_network,
            set_max_active,
            reset_usage,
            reveal
        ])
        .build(tauri::generate_context!())
        .expect("failed to start the app");

    app.run(|app, event| match event {
        // Closing the window ends the app. Downloads stop here, with their journals
        // saved, rather than only on the exit event: once a test left the process
        // running windowless, still downloading, after the window had closed.
        RunEvent::WindowEvent { label, event: WindowEvent::Destroyed, .. } if label == "main" => {
            app.state::<Queue>().shutdown();
            app.exit(0);
        }
        RunEvent::Exit => app.state::<Queue>().shutdown(),
        _ => {}
    });
}
