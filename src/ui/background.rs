//! Fondo de la ventana: imagen a pantalla completa (wallpaper) con degradado
//! oscuro y un tinte del acento, estilo CMClient.
//!
//! La textura se cachea por (ruta, mtime, desenfoque): decodificar + difuminar
//! solo pasa una vez por imagen. El pintado va en la capa `background`, debajo
//! de todos los paneles, que se vuelven translúcidos cuando hay fondo.

use std::path::{Path, PathBuf};

use egui::{Color32, Rect, TextureHandle, TextureOptions, Vec2};

use crate::ui::theme;

/// Carga (una vez) y devuelve la textura difuminada del fondo. `None` si la
/// imagen no se puede leer o decodificar.
pub fn texture(ctx: &egui::Context, path: &Path, blur: bool) -> Option<TextureHandle> {
    let mtime = std::fs::metadata(path)
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let key = format!("wallpaper:{}?v={mtime}&blur={blur}", path.display());
    if let Some(handle) = ctx.data_mut(|data| data.get_temp::<TextureHandle>(egui::Id::new(&key))) {
        return Some(handle);
    }
    let handle = load(ctx, path, blur, &key);
    ctx.data_mut(|data| {
        if let Some(handle) = &handle {
            data.insert_temp(egui::Id::new(key), handle.clone());
        }
    });
    handle
}

fn load(ctx: &egui::Context, path: &Path, blur: bool, key: &str) -> Option<TextureHandle> {
    let img = image::open(path).ok()?.into_rgba8();
    // Reducir antes de difuminar: un blur sobre una imagen pequeña es casi
    // gratis y el fondo va tapado por el degradado, el detalle no se ve.
    let small = if img.width().max(img.height()) > 1024.0 as u32 {
        let scale = 1024.0 / img.width().max(img.height()) as f32;
        let (w, h) = ((img.width() as f32 * scale) as u32, (img.height() as f32 * scale) as u32);
        image::imageops::resize(&img, w.max(1), h.max(1), image::imageops::FilterType::Triangle)
    } else {
        img
    };
    let soft = if blur {
        image::imageops::blur(&small, 6.0)
    } else {
        small
    };
    let size = [soft.width() as usize, soft.height() as usize];
    let image = egui::ColorImage::from_rgba_unmultiplied(size, soft.into_raw().as_slice());
    Some(ctx.load_texture(key, image, TextureOptions::LINEAR))
}

/// Pinta el fondo en la capa más baja de la ventana: imagen en modo «cover»
/// (recorte centrado), degradado oscuro encima y tinte del acento arriba.
pub fn paint(ctx: &egui::Context, tex: Option<&TextureHandle>) {
    let screen = ctx.screen_rect();
    let painter = ctx.layer_painter(egui::LayerId::background());

    if let Some(tex) = tex {
        let win = screen.size();
        let tex_size = tex.size_vec2();
        // Cover: escala la imagen hasta cubrir la ventana y recorta el exceso
        // por los cuatro lados por igual.
        let scale = (win.x / tex_size.x).max(win.y / tex_size.y);
        let shown = tex_size * scale;
        let overflow = ((shown - win) / 2.0).max(Vec2::ZERO) / tex_size;
        painter.image(
            tex.id(),
            screen,
            Rect::from_min_max(
                egui::pos2(overflow.x, overflow.y),
                egui::pos2(1.0 - overflow.x, 1.0 - overflow.y),
            ),
            Color32::WHITE,
        );
    } else {
        paint_default(&painter, screen);
    }

    // Degradado oscuro: menos tapado arriba (se adivina la imagen), más en la
    // zona de contenido, para que el texto siempre se lea.
    gradient_rect(&painter, screen, Color32::from_black_alpha(120), Color32::from_black_alpha(225));

    // Tinte del acento en la esquina superior: la marca del launcher.
    let top = Rect::from_min_size(screen.min, Vec2::new(screen.width(), 220.0));
    gradient_rect(
        &painter,
        top,
        theme::accent().gamma_multiply(0.16),
        Color32::TRANSPARENT,
    );
}

/// Rectángulo con degradado vertical (arriba → abajo).
fn gradient_rect(painter: &egui::Painter, rect: Rect, top: Color32, bottom: Color32) {
    let mut mesh = egui::Mesh::default();
    let base = mesh.vertices.len() as u32;
    mesh.colored_vertex(rect.left_top(), top);
    mesh.colored_vertex(rect.right_top(), top);
    mesh.colored_vertex(rect.right_bottom(), bottom);
    mesh.colored_vertex(rect.left_bottom(), bottom);
    mesh.add_triangle(base, base + 1, base + 2);
    mesh.add_triangle(base, base + 2, base + 3);
    painter.add(egui::Shape::mesh(mesh));
}

/// Fondo por defecto (sin imagen): degradado profundo + resplandores suaves
/// del acento, para que la ventana luzca "CMClient" desde el primer arranque
/// sin depender de capturas o imágenes del usuario.
fn paint_default(painter: &egui::Painter, screen: Rect) {
    gradient_rect(
        painter,
        screen,
        Color32::from_rgb(0x10, 0x17, 0x13),
        Color32::from_rgb(0x06, 0x08, 0x07),
    );
    glow(painter, screen.left_top() + egui::vec2(60.0, -20.0), screen.height() * 0.9, theme::accent(), 0.10);
    glow(
        painter,
        screen.right_bottom() - egui::vec2(40.0, 60.0),
        screen.height() * 0.7,
        theme::accent_soft(),
        0.05,
    );
}

/// Resplandor radial simulado con anillos concéntricos (barato y estable).
fn glow(painter: &egui::Painter, center: egui::Pos2, radius: f32, color: Color32, strength: f32) {
    let steps = 7;
    for i in 0..steps {
        let t = i as f32 / steps as f32;
        painter.circle_filled(
            center,
            radius * (1.0 - t * 0.75),
            color.gamma_multiply(strength * (1.0 - t)),
        );
    }
}

/// Decide qué imagen usar de fondo: la personalizada si existe y sigue ahí;
/// si no, la captura más reciente de la instancia seleccionada (el fondo se
/// personaliza solo, con tus propias fotos).
pub fn resolve_path(custom: Option<&PathBuf>, latest_shot: Option<&Path>) -> Option<PathBuf> {
    if let Some(path) = custom {
        if path.is_file() {
            return Some(path.clone());
        }
    }
    latest_shot.map(Path::to_path_buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefiere_la_imagen_personalizada_si_existe() {
        assert_eq!(
            resolve_path(Some(&PathBuf::from("/no/existe.jpg")), Some(Path::new("/shot.png"))),
            Some(PathBuf::from("/shot.png"))
        );
    }

    #[test]
    fn sin_personalizada_usa_la_captura() {
        assert_eq!(
            resolve_path(None, Some(Path::new("/shot.png"))),
            Some(PathBuf::from("/shot.png"))
        );
        assert_eq!(resolve_path(None, None), None);
    }
}
