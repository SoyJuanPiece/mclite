//! Widgets reutilizables: badges, control segmentado y progreso.

use egui::{Color32, CornerRadius, FontId, RichText, Stroke, Ui};
use crate::loaders::LoaderKind;

use crate::ui::theme;

/// Color de badge propio de cada cargador.
pub fn loader_color(kind: LoaderKind) -> Color32 {
    match kind {
        LoaderKind::Vanilla => Color32::from_rgb(0x3C, 0x85, 0x27),
        LoaderKind::Fabric => Color32::from_rgb(0xC2, 0x9A, 0x62),
        LoaderKind::Quilt => Color32::from_rgb(0x8A, 0x5C, 0xC0),
        LoaderKind::Forge => Color32::from_rgb(0xA6, 0x3A, 0x2E),
        LoaderKind::NeoForge => Color32::from_rgb(0x1F, 0x8A, 0x70),
        LoaderKind::OptiFine => Color32::from_rgb(0x2F, 0x7F, 0xBF),
    }
}

/// Pastilla redondeada de color con texto blanco.
pub fn badge(ui: &mut Ui, text: &str, fill: Color32) {
    egui::Frame::new()
        .fill(fill)
        .inner_margin(egui::Margin::same(5))
        .show(ui, |ui| {
            ui.label(RichText::new(text).strong().small().color(Color32::WHITE));
        });
}

/// Rótulo de sección en gris.
pub fn section(ui: &mut Ui, text: &str) {
    ui.label(RichText::new(text).small().strong().color(theme::MUTED));
}

/// Píldora de pestaña (segmentado): seleccionada = acento, si no, tarjeta.
/// Devuelve true solo en el frame del clic.
pub fn segmented_pill(ui: &mut Ui, selected: bool, text: &str) -> bool {
    let response = egui::Frame::new()
        .fill(if selected { theme::accent() } else { theme::CARD })
        .stroke(egui::Stroke::new(
            1.0_f32,
            if selected { theme::accent() } else { theme::BORDER },
        ))
        .corner_radius(egui::CornerRadius::same(14))
        .inner_margin(egui::Margin::symmetric(12, 5))
        .show(ui, |ui| {
            ui.label(
                RichText::new(text)
                    .small()
                    .strong()
                    .family(theme::semibold())
                    .color(if selected { egui::Color32::WHITE } else { theme::TEXT }),
            );
        })
        .response
        .interact(egui::Sense::click());
    response.on_hover_cursor(egui::CursorIcon::PointingHand).clicked()
}

/// Recorta texto largo con elipsis al centro: útil para rutas y valores
/// largos en pistas de una línea ("...\\versions\\1.21.4").
pub fn collapse(text: &str, max: usize) -> String {
    let count = text.chars().count();
    if count <= max {
        return text.to_string();
    }
    let keep = max.saturating_sub(1);
    let head = keep / 2;
    let tail = keep - head;
    let start = text
        .char_indices()
        .nth(count - tail)
        .map(|(i, _)| i)
        .unwrap_or(0);
    let mut out = String::new();
    out.push_str(&text.chars().take(head).collect::<String>());
    out.push('…');
    out.push_str(&text[start..]);
    out
}

/// Control segmentado con contenedor (pista redondeada, seleccionado en acento).
pub fn segmented_boxed<T: PartialEq + Copy>(
    ui: &mut Ui,
    current: T,
    options: &[(T, &'static str, bool, Option<&'static str>)],
) -> Option<T> {
    let mut chosen = None;
    egui::Frame::new()
        .fill(theme::INPUT)
        .stroke(Stroke::new(1.0_f32, theme::BORDER))
        .corner_radius(CornerRadius::same(8))
        .inner_margin(egui::Margin::same(3))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                for (value, label, enabled, note) in options {
                    let selected = *value == current;
                    let text = RichText::new(*label).size(13.5).strong();
                    let button = egui::Button::selectable(selected, text)
                        .fill(if selected {
                            theme::accent()
                        } else {
                            Color32::TRANSPARENT
                        })
                        .corner_radius(CornerRadius::same(6));
                    let response = ui.add_enabled(*enabled, button);
                    if response.clicked() {
                        chosen = Some(*value);
                    }
                    match note {
                        Some(note) if *enabled => {
                            response.on_hover_text(*note);
                        }
                        Some(note) => {
                            response.on_disabled_hover_text(*note);
                        }
                        None => {}
                    }
                }
            });
        });
    chosen
}

/// Control segmentado (`Vanilla | Fabric | ...`).
///
/// Las opciones deshabilitadas se muestran atenuadas y con la nota al pasar el
/// ratón, en vez de ocultarse: así el usuario ve que están previstas.
/// Devuelve la opción elegida, si cambió.
pub fn segmented<T: PartialEq + Copy>(
    ui: &mut Ui,
    current: T,
    options: &[(T, &'static str, bool, Option<&'static str>)],
) -> Option<T> {
    let mut chosen = None;
    ui.horizontal_wrapped(|ui| {
        for (value, label, enabled, note) in options {
            let response = if *enabled {
                ui.selectable_label(*value == current, *label)
            } else {
                ui.add_enabled(false, egui::Button::new(*label))
            };
            if response.clicked() {
                chosen = Some(*value);
            }
            match note {
                Some(note) if *enabled => {
                    response.on_hover_text(*note);
                }
                Some(note) => {
                    response.on_disabled_hover_text(*note);
                }
                None => {}
            }
        }
    });
    chosen
}

/// Botón gigante estilo CMClient: degradado del acento, glow detrás y texto
/// centrado. Con `progress = Some((done, total, label, phase, eta))` se convierte
/// en barra de progreso (relleno degradado + porcentaje grande en el centro).
/// Devuelve true solo en el frame del clic (nunca con progreso activo).
pub fn hero_button(
    ui: &mut Ui,
    label: &str,
    enabled: bool,
    progress: Option<(u64, u64, &str, &str, Option<String>)>,
) -> bool {
    let height = 64.0;
    let width = ui.available_width();
    let (rect, response) = ui.allocate_exact_size(egui::vec2(width, height), egui::Sense::click());
    let response = response.on_hover_cursor(egui::CursorIcon::PointingHand);
    let clicked = enabled && progress.is_none() && response.clicked();

    let hovered_t = ui
        .ctx()
        .animate_value_with_time(response.id, u8::from(enabled && response.hovered()) as f32, 0.12);
    let painter = ui.painter();
    let radius = CornerRadius::same(16);

    // Glow: anillos concéntricos translúcidos (el painter no tiene sombras).
    let glow = 0.22 + 0.16 * hovered_t;
    for grow in [6.0, 13.0, 22.0] {
        painter.rect_filled(
            rect.expand(grow),
            radius,
            theme::accent().gamma_multiply(glow * (1.0 - grow / 30.0)),
        );
    }

    // Relleno con degradado vertical (claro arriba) que se aclara al hover.
    let accent = theme::accent().lerp_to_gamma(Color32::WHITE, 0.10 * hovered_t);
    let base_top = accent.gamma_multiply(1.35).gamma_multiply(0.75);
    let base_bottom = accent.gamma_multiply(0.75);
    if let Some((done, total, label, phase, eta)) = progress {
        // Pista.
        painter.rect_filled(rect, radius, theme::INPUT);
        painter.rect_stroke(
            rect,
            radius,
            Stroke::new(1.0_f32, theme::BORDER),
            egui::StrokeKind::Inside,
        );
        let fraction = if total == 0 { 0.0 } else { (done as f32 / total as f32).clamp(0.0, 1.0) };
        if fraction > 0.0 {
            let fill = egui::Rect::from_min_max(
                rect.left_top(),
                [rect.left() + (rect.width() * fraction).max(height), rect.bottom()].into(),
            );
            gradient_rect(painter, fill, radius, base_top, base_bottom);
        }
        let pct = (fraction * 100.0).round();
        painter.text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            format!("{pct}%"),
            FontId::new(24.0, theme::semibold()),
            Color32::WHITE,
        );
        let suffix = eta.map(|eta| format!(" · {eta}")).unwrap_or_default();
        painter.text(
            [rect.center().x, rect.bottom() - 12.0].into(),
            egui::Align2::CENTER_CENTER,
            format!("{label} · {phase}: {done}/{total}{suffix}"),
            FontId::proportional(12.0),
            theme::TEXT,
        );
    } else {
        let dim = if enabled { 1.0 } else { 0.45 };
        gradient_rect(
            painter,
            rect,
            radius,
            base_top.gamma_multiply(dim),
            base_bottom.gamma_multiply(dim),
        );
        painter.rect_stroke(
            rect,
            radius,
            Stroke::new(1.0_f32, theme::accent_soft().gamma_multiply(0.7 * dim)),
            egui::StrokeKind::Inside,
        );
        let scale = 1.0 + 0.015 * hovered_t;
        painter.text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            format!("{label}"),
            FontId::new(22.0 * scale, theme::semibold()),
            Color32::WHITE.gamma_multiply(dim),
        );
    }
    clicked
}

/// Rectángulo redondeado con degradado vertical: abanico de triángulos desde
/// el centro hacia el perímetro (arcos incluidos), interpolando el color por
/// altura. egui no gradúa rects redondeados, así que se tesela a mano.
fn gradient_rect(
    painter: &egui::Painter,
    rect: egui::Rect,
    radius: CornerRadius,
    top: Color32,
    bottom: Color32,
) {
    let r = radius.nw.min(radius.ne).min(radius.se).min(radius.sw) as f32;
    let r = r.min(rect.width() / 2.0).min(rect.height() / 2.0);
    let h = rect.height().max(1.0);
    let color_at = |p: egui::Pos2| top.lerp_to_gamma(bottom, ((p.y - rect.top()) / h).clamp(0.0, 1.0));

    let mut outline: Vec<egui::Pos2> = Vec::new();
    let arc = |cx: f32, cy: f32, from: f32, to: f32| {
        (0..=8).map(move |i| {
            let t = from + (to - from) * (i as f32 / 8.0);
            egui::pos2(cx + r * t.cos(), cy + r * t.sin())
        })
    };
    let (l, tp, rt, bt) = (rect.left(), rect.top(), rect.right(), rect.bottom());
    if r <= 0.0 {
        outline.extend([egui::pos2(l, tp), egui::pos2(rt, tp), egui::pos2(rt, bt), egui::pos2(l, bt)]);
    } else {
        outline.push(egui::pos2(l + r, tp));
        outline.extend(arc(rt - r, tp + r, -std::f32::consts::FRAC_PI_2, 0.0).skip(1));
        outline.push(egui::pos2(rt, bt - r));
        outline.extend(arc(rt - r, bt - r, 0.0, std::f32::consts::FRAC_PI_2).skip(1));
        outline.push(egui::pos2(l + r, bt));
        outline.extend(arc(l + r, bt - r, std::f32::consts::FRAC_PI_2, std::f32::consts::PI).skip(1));
        outline.push(egui::pos2(l, tp + r));
        outline.extend(
            arc(l + r, tp + r, std::f32::consts::PI, 1.5 * std::f32::consts::PI).skip(1),
        );
    }

    let mut mesh = egui::Mesh::default();
    let center = mesh.vertices.len() as u32;
    mesh.colored_vertex(rect.center(), color_at(rect.center()));
    let first = mesh.vertices.len() as u32;
    for p in &outline {
        mesh.colored_vertex(*p, color_at(*p));
    }
    let n = outline.len() as u32;
    for i in 0..n {
        mesh.add_triangle(center, first + i, first + (i + 1) % n);
    }
    painter.add(egui::Shape::mesh(mesh));
}

/// Barra de progreso propia: pista oscura redondeada, relleno de acento con
/// punta brillante y texto encima (fase, contador y ETA). Con `total == 0`
/// muestra spinner y fase.
pub fn progress(ui: &mut Ui, label: &str, phase: &str, done: u64, total: u64, eta: Option<String>) {
    if total == 0 {
        ui.horizontal(|ui| {
            ui.spinner();
            ui.label(format!("{label} · {phase}…"));
        });
        return;
    }

    let fraction = (done as f32 / total as f32).clamp(0.0, 1.0);
    let height = 22.0;
    let width = ui.available_width();
    let (rect, _) = ui.allocate_exact_size(egui::vec2(width, height), egui::Sense::hover());
    let painter = ui.painter();
    let radius = CornerRadius::same(height as u8 / 2);

    // Pista.
    painter.rect_filled(rect, radius, theme::INPUT);
    painter.rect_stroke(rect, radius, Stroke::new(1.0_f32, theme::BORDER), egui::StrokeKind::Inside);

    // Relleno.
    if fraction > 0.0 {
        let fill_rect = egui::Rect::from_min_max(
            rect.left_top(),
            [rect.left() + (rect.width() * fraction).max(height), rect.bottom()].into(),
        );
        painter.rect_filled(fill_rect, radius, theme::accent());
        // Punta más clara (efecto de avance).
        let tip_w = 8.0_f32.min(fill_rect.width() * 0.3);
        painter.rect_filled(
            egui::Rect::from_min_max(
                [fill_rect.right() - tip_w, fill_rect.top()].into(),
                fill_rect.right_bottom(),
            ),
            radius,
            theme::accent_soft(),
        );
    }

    // Texto centrado: fase · done/total · eta.
    let suffix = eta.map(|eta| format!(" · {eta}")).unwrap_or_default();
    painter.text(
        rect.center(),
        egui::Align2::CENTER_CENTER,
        format!("{label} · {phase}: {done}/{total}{suffix}"),
        FontId::proportional(12.5),
        theme::TEXT,
    );
}
