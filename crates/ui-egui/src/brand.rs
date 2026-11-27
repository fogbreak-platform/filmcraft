//! Clean-room application mark drawn with Tidal Strata typography.

/// Wordmark texture handle (no bundled proprietary logo asset).
pub fn wordmark(_ctx: &egui::Context, _dark: bool) -> Option<egui::TextureHandle> {
    None
}

/// Draw clean wordmark text at `left_center` (vertically centred).
pub fn paint_wordmark(ui: &egui::Ui, left_center: egui::Pos2, height: f32, _dark: bool) -> Option<egui::Rect> {
    let font = crate::theme::Tokens::ui(height * 0.85);
    let accent = egui::Color32::from_rgb(0x08, 0x7f, 0x9c);
    let galley = ui.painter().layout_no_wrap("Fogbreak Film".to_string(), font, accent);
    let rect = egui::Rect::from_min_size(egui::pos2(left_center.x, left_center.y - galley.size().y / 2.0), galley.size());
    ui.painter().galley(rect.min, galley, accent);
    Some(rect)
}
