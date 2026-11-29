//! Barra superior estilo CMClient: logo, pestañas de navegación y tarjeta de
//! cuenta con la cabeza del skin de Minecraft.

use egui::{Color32, RichText, Sense};

use crate::app::{McLiteApp, Screen};
use crate::ui::{theme, widgets};

/// Cabeza del skin (cara 8×8 escalada) cacheada por (nick, mtime).
/// `None` si no hay skin en caché aún (cuenta offline sin skin descargada).
fn head_texture(ui: &mut egui::Ui, app: &McLiteApp, nick: &str) -> Option<egui::TextureHandle> {
    let path = app
        .paths
        .root()
        .join("cache")
        .join("skins")
        .join(format!("{}.png", crate::core::paths::sanitize(nick)));
    let mtime = std::fs::metadata(&path)
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs())?;
    let bytes = std::fs::read(&path).ok()?;
    let key = format!("face:{nick}?v={mtime}");
    let rgba = crate::core::skins::face_rgba(&bytes, 8)?;
    let image = egui::ColorImage::from_rgba_unmultiplied([64, 64], &rgba);
    let handle = ui.ctx().load_texture(key.clone(), image, egui::TextureOptions::NEAREST);
    ui.ctx().data_mut(|data| data.insert_temp(egui::Id::new(key), handle.clone()));
    Some(handle)
}

pub fn show(app: &mut McLiteApp, ctx: &egui::Context, translucent: bool) {
    let fill = if translucent {
        Color32::from_black_alpha(120)
    } else {
        theme::SIDEBAR
    };
    egui::TopBottomPanel::top("topbar")
        .frame(
            egui::Frame::new()
                .fill(fill)
                .inner_margin(egui::Margin::symmetric(16, 8)),
        )
        .show(ctx, |ui| {
            let screen = app.screen;
            ui.horizontal(|ui| {
                ui.add_space(2.0);
                theme::grass_block(ui, 22.0);
                ui.label(
                    RichText::new("McLite")
                        .size(17.0)
                        .family(theme::semibold())
                        .color(theme::accent_soft()),
                );
                ui.add_space(18.0);

                // ── Pestañas ──
                let tabs = [
                    (Screen::Home, "INICIO"),
                    (Screen::New, "NUEVA"),
                    (Screen::Settings, "AJUSTES"),
                ];
                for (target, label) in tabs {
                    let active = match target {
                        Screen::Home => screen == Screen::Home,
                        Screen::New | Screen::Edit => {
                            screen == Screen::New || screen == Screen::Edit
                        }
                        Screen::Settings => screen == Screen::Settings,
                    };
                    if widgets::segmented_pill(ui, active, label) {
                        match target {
                            Screen::New => app.open_new(),
                            other => app.screen = other,
                        }
                    }
                }

                // ── Cuenta (derecha) ──
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let nick = app
                        .msa_session
                        .as_ref()
                        .map(|s| s.username.clone())
                        .unwrap_or_else(|| app.config.username_or_default());
                    let is_msa = app.msa_session.is_some();

                    widgets::badge(
                        ui,
                        if is_msa { "Microsoft" } else { "Offline" },
                        if is_msa {
                            theme::accent_soft().gamma_multiply(0.55)
                        } else {
                            theme::CARD_ELEVATED
                        },
                    );

                    let head = head_texture(ui, app, &nick);
                    let (rect, response) =
                        ui.allocate_exact_size(egui::vec2(26.0, 26.0), Sense::click());
                    match &head {
                        Some(texture) => {
                            ui.painter().image(
                                texture.id(),
                                rect,
                                egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                                Color32::WHITE,
                            );
                        }
                        None => {
                            ui.painter()
                                .circle_filled(rect.center(), 13.0, theme::avatar_fill(&nick));
                            ui.painter().text(
                                rect.center(),
                                egui::Align2::CENTER_CENTER,
                                &nick.chars().take(1).collect::<String>().to_uppercase(),
                                egui::FontId::new(12.0, theme::semibold()),
                                Color32::WHITE,
                            );
                        }
                    }
                    ui.label(RichText::new(&nick).strong());
                    if response.clicked() {
                        app.screen = Screen::Settings;
                    }
                    response.on_hover_text(if is_msa {
                        "Cuenta Microsoft — clic para gestionar"
                    } else {
                        "Cuenta offline — clic para cambiar en Ajustes"
                    });
                });
            });
        });
}
