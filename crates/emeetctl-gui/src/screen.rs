//! Escolha do que gravar da tela: monitores, áreas de trabalho e janelas, com
//! uma prévia do quadro. Quem fala com o X11 é uma thread, para a interface não
//! esperar; ela descansa quando a escolha não está à vista.

use crate::theme::{self, CARD_EDGE, MUTED};
use eframe::egui::{self, Color32, ColorImage, RichText};
use emeetctl_core::capture::{self, Grabber, Target, Targets};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const REFRESH: Duration = Duration::from_millis(800);
/// A prévia nunca passa deste tamanho.
const PREVIEW: (u32, u32) = (720, 405);

#[derive(Default)]
struct Shared {
    /// Última vez em que a escolha apareceu na interface.
    seen: Option<Instant>,
    selected: Vec<Target>,
    targets: Targets,
    /// O quadro e a escolha de que ele é.
    frame: Option<(Vec<Target>, ColorImage)>,
    error: Option<String>,
}

pub struct Picker {
    shared: Arc<Mutex<Shared>>,
    texture: Option<(Vec<Target>, egui::TextureHandle)>,
    pub selected: Vec<Target>,
    pub fps: u32,
}

impl Picker {
    pub fn new(ctx: &egui::Context) -> Picker {
        let shared = Arc::new(Mutex::new(Shared::default()));
        let (weak, ctx) = (Arc::downgrade(&shared), ctx.clone());
        std::thread::spawn(move || {
            while let Some(s) = weak.upgrade() {
                look(&s, &ctx);
                drop(s);
                std::thread::sleep(REFRESH);
            }
        });
        Picker {
            shared,
            texture: None,
            selected: vec![],
            fps: 30,
        }
    }

    pub fn ui(&mut self, ui: &mut egui::Ui) {
        let (targets, error) = {
            let mut s = self.shared.lock().unwrap();
            s.seen = Some(Instant::now());
            if !s.targets.monitors.is_empty() {
                // janela que fechou sai da escolha
                self.selected.retain(|t| exists(&s.targets, t));
            }
            s.selected = self.selected.clone();
            if let Some((of, img)) = s.frame.take() {
                let t = ui
                    .ctx()
                    .load_texture("screen", img, egui::TextureOptions::LINEAR);
                self.texture = Some((of, t));
            }
            (s.targets.clone(), s.error.clone())
        };
        ui.ctx().request_repaint_after(REFRESH);
        if let Some(e) = error {
            ui.label(RichText::new(e).color(Color32::from_rgb(230, 170, 80)));
            return;
        }
        self.preview(ui);
        ui.add_space(6.0);
        egui::ScrollArea::vertical()
            .id_salt("screen-targets")
            .max_height(150.0)
            .auto_shrink([false, true])
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 2.0;
                ui.spacing_mut().interact_size.y = 22.0;
                if row(ui, self.selected.is_empty(), "Tela inteira") {
                    self.selected.clear();
                }
                heading(ui, "Monitores");
                for m in &targets.monitors {
                    let main = if m.primary { ", principal" } else { "" };
                    let label = format!("{} ({}×{}{main})", m.name, m.rect.width, m.rect.height);
                    let name = m.name.clone();
                    self.choice(ui, Target::Monitor { name }, label);
                }
                heading(ui, "Áreas de trabalho");
                for w in &targets.workspaces {
                    let here = if w.current { " (à vista)" } else { "" };
                    let t = Target::Workspace {
                        number: w.number,
                        monitor: None,
                    };
                    self.choice(ui, t, format!("{} · {}{here}", w.number, w.name));
                }
                heading(ui, "Janelas");
                for w in &targets.windows {
                    let area = targets
                        .workspaces
                        .iter()
                        .find(|a| Some(a.number) == w.workspace);
                    let area = area.map_or("todas as áreas", |a| a.name.as_str());
                    self.choice(
                        ui,
                        Target::Window { id: w.id },
                        format!("{}  ·  {area}", w.title),
                    );
                }
            });
        ui.add_space(6.0);
        let rates = [15, 30];
        let current = rates.iter().position(|f| *f == self.fps);
        if let Some(i) = theme::segmented(ui, &["15 quadros/s", "30 quadros/s"], current) {
            self.fps = rates[i];
        }
    }

    fn choice(&mut self, ui: &mut egui::Ui, t: Target, label: String) {
        if row(ui, self.selected.contains(&t), &label) {
            toggle(&mut self.selected, t);
        }
    }

    fn preview(&self, ui: &mut egui::Ui) {
        let w = ui.available_width();
        let size = egui::vec2(w, (w * 9.0 / 16.0).min(130.0));
        let (rect, _) = ui.allocate_exact_size(size, egui::Sense::hover());
        let p = ui.painter();
        p.rect_filled(rect, 10.0, Color32::BLACK);
        let stroke = egui::Stroke::new(1.0, CARD_EDGE);
        p.rect_stroke(rect, 10.0, stroke, egui::StrokeKind::Inside);
        match &self.texture {
            Some((of, t)) if *of == self.selected => {
                let img = t.size_vec2();
                let k = (rect.width() / img.x).min(rect.height() / img.y);
                let at = egui::Rect::from_center_size(rect.center(), img * k);
                egui::Image::new(t).paint_at(ui, at);
            }
            _ => {
                let font = egui::FontId::proportional(13.0);
                let center = egui::Align2::CENTER_CENTER;
                p.text(rect.center(), center, "Montando a prévia…", font, MUTED);
            }
        }
    }
}

/// Uma escolha da lista, com o texto cortado na largura; `true` se clicaram.
fn row(ui: &mut egui::Ui, mut on: bool, label: &str) -> bool {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 4.0;
        let mark = ui.checkbox(&mut on, "").clicked();
        let text = egui::Label::new(label)
            .truncate()
            .sense(egui::Sense::click());
        mark | ui.add(text).on_hover_text(label).clicked()
    })
    .inner
}

fn heading(ui: &mut egui::Ui, text: &str) {
    ui.add_space(6.0);
    ui.label(RichText::new(text).small().color(MUTED));
}

fn toggle(selected: &mut Vec<Target>, t: Target) {
    match selected.iter().position(|s| *s == t) {
        Some(i) => {
            selected.remove(i);
        }
        None => selected.push(t),
    }
}

fn exists(all: &Targets, t: &Target) -> bool {
    match t {
        Target::Screen => true,
        Target::Monitor { name } => all.monitors.iter().any(|m| m.name == *name),
        Target::Workspace { number, .. } => all.workspaces.iter().any(|w| w.number == *number),
        Target::Window { id } => all.windows.iter().any(|w| w.id == *id),
    }
}

/// Lê a lista e monta a prévia, se alguém está olhando.
fn look(shared: &Mutex<Shared>, ctx: &egui::Context) {
    let selected = {
        let s = shared.lock().unwrap();
        if s.seen.is_none_or(|t| t.elapsed() > REFRESH * 3) {
            return;
        }
        s.selected.clone()
    };
    let targets = capture::targets();
    let wanted = match selected.is_empty() {
        true => vec![Target::Screen],
        false => selected.clone(),
    };
    let frame = Grabber::new(&wanted).map(|mut g| {
        let c = g.frame();
        let k = (f64::from(PREVIEW.0) / f64::from(c.width))
            .min(f64::from(PREVIEW.1) / f64::from(c.height))
            .min(1.0);
        let side = |v: u32| ((f64::from(v) * k) as u32).max(1);
        let small = c.shrink(side(c.width), side(c.height));
        let px = small.px.iter().map(|p| {
            let [b, g, r, _] = p.to_le_bytes();
            Color32::from_rgb(r, g, b)
        });
        ColorImage {
            size: [small.width as usize, small.height as usize],
            pixels: px.collect(),
        }
    });
    let mut s = shared.lock().unwrap();
    match targets {
        Ok(t) => {
            s.targets = t;
            s.error = None;
        }
        Err(e) => s.error = Some(e.to_string()),
    }
    if let Ok(img) = frame {
        s.frame = Some((selected, img));
    }
    drop(s);
    ctx.request_repaint();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn choosing_twice_unselects_and_closed_windows_are_gone() {
        let w = Target::Window { id: 7 };
        let mut v = vec![];
        toggle(&mut v, w.clone());
        assert!(v.contains(&w));
        assert!(!exists(&Targets::default(), &w));
        assert!(exists(&Targets::default(), &Target::Screen));
        toggle(&mut v, w);
        assert!(v.is_empty());
    }
}
