use std::path::Path;

use plinx::acp::AcpAgent;
use plinx::{CliBackend, PlinxApp};

struct Plinx(PlinxApp);

impl eframe::App for Plinx {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.0.ui(ui);
    }
}

/// Runs `program`, the executable set in the parameters. When there is none, `PLAUD_BIN`
/// points at another `plaud` executable; the default is the one on PATH, else the one
/// installed with nvm.
fn backend(program: &Path) -> CliBackend {
    if !program.as_os_str().is_empty() {
        return CliBackend::new(program);
    }
    std::env::var_os("PLAUD_BIN").map_or_else(CliBackend::default, CliBackend::new)
}

fn main() -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Plinx")
            .with_inner_size([1200.0, 800.0]),
        ..Default::default()
    };
    eframe::run_native(
        "Plinx",
        options,
        Box::new(|_cc| {
            let app = PlinxApp::new(backend).with_assistant_factory(AcpAgent::new);
            Ok(Box::new(Plinx(app)))
        }),
    )
}
