//! Point d'entrée : bascule entre interface graphique et mode automatisé.
//!
//! Le même binaire sert les deux usages : lorsque `--url` ou `--csv` est
//! fourni, le traitement s'exécute en ligne de commande ; sinon l'interface
//! graphique s'ouvre.

// Le binaire est compilé en sous-système « windows » : aucune fenêtre de
// console n'apparaît au lancement de l'interface. En mode ligne de commande,
// on se rattache à la console du terminal appelant pour que la sortie reste
// visible (voir `attach_parent_console`).
#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

mod cli;
mod ui;

use clap::Parser;
use tracing_subscriber::EnvFilter;

use crate::cli::Cli;

fn main() -> std::process::ExitCode {
    #[cfg(target_os = "windows")]
    attach_parent_console();

    init_tracing();

    let cli = Cli::parse();
    if cli.url.is_some() || cli.csv.is_some() {
        cli::run(cli)
    } else {
        ui::run(cli)
    }
}

/// Journalisation vers `stderr` (niveau `info` par défaut, surchargeable via `RUST_LOG`).
fn init_tracing() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .try_init();
}

/// Se rattache à la console du processus parent (terminal) si elle existe.
///
/// Sans effet lorsque l'application est lancée par double-clic : l'interface
/// graphique n'affiche alors aucune console. Aucun descripteur n'est remplacé
/// s'il est déjà valide, afin de préserver les redirections du shell.
#[cfg(target_os = "windows")]
fn attach_parent_console() {
    use core::ffi::c_void;

    #[link(name = "kernel32")]
    extern "system" {
        fn AttachConsole(dw_process_id: u32) -> i32;
        fn GetStdHandle(n_std_handle: u32) -> *mut c_void;
        fn SetStdHandle(n_std_handle: u32, h_handle: *mut c_void) -> i32;
        fn CreateFileW(
            lp_file_name: *const u16,
            dw_desired_access: u32,
            dw_share_mode: u32,
            lp_security_attributes: *const c_void,
            dw_creation_disposition: u32,
            dw_flags_and_attributes: u32,
            h_template_file: *mut c_void,
        ) -> *mut c_void;
    }

    const ATTACH_PARENT_PROCESS: u32 = u32::MAX;
    const STD_INPUT_HANDLE: u32 = -10_i32 as u32;
    const STD_OUTPUT_HANDLE: u32 = -11_i32 as u32;
    const STD_ERROR_HANDLE: u32 = -12_i32 as u32;
    const GENERIC_READ: u32 = 0x8000_0000;
    const GENERIC_WRITE: u32 = 0x4000_0000;
    const FILE_SHARE_READ: u32 = 0x0000_0001;
    const FILE_SHARE_WRITE: u32 = 0x0000_0002;
    const OPEN_EXISTING: u32 = 3;
    const INVALID_HANDLE_VALUE: isize = -1;

    /// Ouvre un périphérique console (`CONOUT$`, `CONIN$`).
    unsafe fn open(name: &str, access: u32) -> *mut c_void {
        let mut wide: Vec<u16> = name.encode_utf16().collect();
        wide.push(0);
        CreateFileW(
            wide.as_ptr(),
            access,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            core::ptr::null(),
            OPEN_EXISTING,
            0,
            core::ptr::null_mut(),
        )
    }

    unsafe {
        // Échoue sans bruit lorsqu'il n'y a pas de console parente (double-clic).
        if AttachConsole(ATTACH_PARENT_PROCESS) == 0 {
            return;
        }

        let output = open("CONOUT$", GENERIC_WRITE);
        if output as isize != INVALID_HANDLE_VALUE {
            if GetStdHandle(STD_OUTPUT_HANDLE).is_null() {
                SetStdHandle(STD_OUTPUT_HANDLE, output);
            }
            if GetStdHandle(STD_ERROR_HANDLE).is_null() {
                SetStdHandle(STD_ERROR_HANDLE, output);
            }
        }

        let input = open("CONIN$", GENERIC_READ);
        if input as isize != INVALID_HANDLE_VALUE && GetStdHandle(STD_INPUT_HANDLE).is_null() {
            SetStdHandle(STD_INPUT_HANDLE, input);
        }
    }
}
