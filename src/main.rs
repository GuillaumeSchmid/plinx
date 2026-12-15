use plinx::{CliBackend, PlinxApp};

struct Plinx(PlinxApp);

impl eframe::App for Plinx {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.0.ui(ui);
    }
}

fn main() -> eframe::Result {
    // `PLAUD_BIN` points at another `plaud` executable; the default is the one on PATH,
    // else the one installed with nvm.
    let backend = std::env::var_os("PLAUD_BIN").map_or_else(CliBackend::default, CliBackend::new);
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Plinx")
            .with_inner_size([1200.0, 800.0]),
        ..Default::default()
    };
    eframe::run_native(
        "Plinx",
        options,
        Box::new(move |_cc| Ok(Box::new(Plinx(PlinxApp::new(backend))))),
    )
}
