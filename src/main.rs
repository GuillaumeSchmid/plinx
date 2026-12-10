use plinx::{CliBackend, PlinxApp};

struct Plinx(PlinxApp);

impl eframe::App for Plinx {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.0.ui(ui);
    }
}

fn main() -> eframe::Result {
    // `PLAUD_BIN` points at another `plaud` executable; the default is the one on PATH.
    let program = std::env::var_os("PLAUD_BIN").unwrap_or_else(|| "plaud".into());
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Plinx")
            .with_inner_size([1200.0, 800.0]),
        ..Default::default()
    };
    eframe::run_native(
        "Plinx",
        options,
        Box::new(move |_cc| Ok(Box::new(Plinx(PlinxApp::new(CliBackend::new(program)))))),
    )
}
