//! Estado de la ventana, mensajes de los hilos de fondo y bucle de la GUI.
//!
//! Toda la lógica de verdad vive en `core` y `loaders`. Aquí solo se orquesta:
//! descargas, red y detección de Java van a hilos bloqueantes, y sus resultados
//! vuelven por un canal de mensajes que la ventana drena cada frame.

use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Mutex;
use std::time::Duration;

use crate::core::crash;
use crate::core::curseforge;
use crate::core::updater;
use crate::core::logging;
use crate::core::mrpack;
use crate::core::msa;
use crate::core::profiles::{PerformanceProfile, PROFILES};
use crate::core::sessions::SessionHistory;

use crate::core::config::LauncherConfig;
use crate::core::http::HttpClient;
use crate::core::install::{self, InstallOptions, PlayRequest};
use crate::core::instance::{
    now, Instance, InstanceStore, DEFAULT_HEIGHT, DEFAULT_WIDTH,
};
use crate::core::java::{self, JavaInstallation};
use crate::core::manifest::{VersionFilter, VersionManifest};
use crate::core::paths::Paths;
use crate::core::progress::{Progress, ProgressEvent, ProgressSink};
use crate::loaders::{self, LoaderCtx, LoaderKind, LoaderVersion};
use crate::LAUNCHER_VERSION;

use crate::ui::{edit_instance, home, instances, new_instance, settings, theme};

/// Pantalla visible.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Screen {
    Home,
    New,
    Edit,
    Settings,
}

/// Login MSA por device code en curso.
pub struct MsaLogin {
    pub user_code: String,
    pub verify_url: String,
    pub url_with_code: String,
}

/// Lo que los hilos de fondo le cuentan a la ventana.
enum Message {
    Progress(ProgressEvent),
    Manifest(VersionManifest),
    ManifestFailed(String),
    LoaderVersions {
        mc: String,
        kind: LoaderKind,
        result: Result<Vec<LoaderVersion>, String>,
    },
    Javas(Vec<JavaInstallation>),
    /// Versiones de MC que soporta el cargador del formulario (None = sin datos).
    SupportedMcs(Option<Vec<String>>),
    /// Login Microsoft: el código está listo para mostrar.
    MsaCode { code: crate::core::msa::DeviceCode },
    /// Login Microsoft terminó (o falló).
    MsaDone { result: Result<msa::StoredSession, String> },
    /// Backup exportado (ruta del zip resultante).
    BackupDone(String),
    /// Backup importado y registrado como instancia (slug).
    BackupImported(String),
    JobDone(String),
    /// Un modpack (.mrpack arrastrado) terminó de instalarse: recargar el índice
    /// de instancias (se creó en el hilo de fondo) y seleccionar la nueva.
    PackInstalled(String),
    /// Migración OptiFine: la última build de verdad para una instancia (None si
    /// no se pudo consultar o no hay).
    MigrateOptifine { slug: String, latest: Option<String> },
    Failed(String),
    /// El juego terminó (bien o mal): la UI muestra la causa y el log guardado.
    GameExit(crash::GameExit),
    /// Hay una versión más nueva en GitHub (avisar con toast).
    UpdateAvailable { version: String, url: String },
    /// El exe nuevo está verificado y en su sitio: reiniciar para aplicarlo.
    UpdateReady,
    /// La skin del nick premium se resolvió: aplicarla a la instancia actual.
    SkinResolved(Vec<u8>),
    Played {
        slug: String,
    },
    /// El proceso del juego arrancó (para el indicador «En partida» en Home).
    Playing {
        slug: String,
    },
    /// Sesión terminada: segundos jugados para el acumulado de la instancia.
    PlaySession {
        slug: String,
        secs: u64,
    },
    Log(String),
}

/// Puente entre el `Progress` del core y la GUI.
///
/// Dos trabajos, los dos clave para el rendimiento:
///
/// 1. **Despertar la GUI por evento.** Cada envío pide un repintado (`request_repaint`),
///    así la app reposa al 0 % de CPU cuando no pasa nada y se redibuja solo cuando
///    llega algo — en vez de repintar 8 veces por segundo "por si acaso".
/// 2. **Coalescer el progreso.** Con miles de descargas pequeñas los `Advance` llegan
///    más rápido de lo que vale un frame; se acumulan y se envían juntos como máximo
///    cada ~33 ms (≈30 fps de barra). Fase y mensajes pasan al instante.
struct GuiSink {
    tx: Mutex<MsgTx>,
    /// Acumulador de Advance pendientes + instante del último envío.
    pending: Mutex<(u64, std::time::Instant)>,
}

/// Ventana de agregación del progreso: un frame a 30 fps.
const PROGRESS_INTERVAL: std::time::Duration = std::time::Duration::from_millis(33);

/// Canal de mensajes que despierta la GUI en cada envío. Todos los hilos lo
/// usan: así ningún mensaje (manifiesto, fin de trabajo, línea del juego…)
/// se queda dormido esperando un repintado que no va a llegar.
#[derive(Clone)]
struct MsgTx(
    Sender<Message>,
    egui::Context,
    /// Silencio para `Message::Log` mientras el juego corre: cada línea del log
    /// pedía un repintado (miles por sesión) y eso es justo lo que no queremos
    /// cuando el launcher está en segundo plano. El log sigue acumulándose; lo
    /// que no hace es forzar fotogramas.
    std::sync::Arc<std::sync::atomic::AtomicBool>,
);

impl MsgTx {
    fn send(&self, message: Message) {
        let quiet = matches!(message, Message::Log(_))
            && self.2.load(std::sync::atomic::Ordering::Relaxed);
        let _ = self.0.send(message);
        if !quiet {
            self.1.request_repaint();
        }
    }

    /// Silencia (o desilencia) los repintados por líneas del log.
    fn set_quiet(&self, on: bool) {
        self.2
            .store(on, std::sync::atomic::Ordering::Relaxed);
    }
}

impl GuiSink {
    fn new(msg_tx: MsgTx) -> Self {
        Self {
            tx: Mutex::new(msg_tx),
            pending: Mutex::new((0, std::time::Instant::now() - PROGRESS_INTERVAL)),
        }
    }

    /// Envía lo acumulado ya (fin de trabajo, fase nueva, etc.).
    fn flush_pending(&self) {
        if let Ok(mut pending) = self.pending.lock() {
            let (accumulated, _) = std::mem::replace(
                &mut *pending,
                (0, std::time::Instant::now()),
            );
            if accumulated > 0 {
                if let Ok(tx) = self.tx.lock() {
                    tx.send(Message::Progress(ProgressEvent::Advance(accumulated)));
                    tx.1.request_repaint();
                }
            }
        }
    }
}

impl ProgressSink for GuiSink {
    fn emit(&self, event: ProgressEvent) {
        match event {
            ProgressEvent::Advance(step) => {
                let due = {
                    let Ok(mut pending) = self.pending.lock() else {
                        return;
                    };
                    pending.0 += step;
                    let due = pending.1.elapsed() >= PROGRESS_INTERVAL;
                    if due {
                        pending.1 = std::time::Instant::now();
                    }
                    due
                };
                if due {
                    self.flush_pending();
                }
            }
            // Fases, mensajes y demás: urgentes, sin coalescer.
            other => {
                if let Ok(tx) = self.tx.lock() {
                    tx.send(Message::Progress(other));
                }
            }
        }
    }
}

/// Trabajo en curso (instalación, reparación o juego en marcha).
pub struct Job {
    pub label: String,
    pub phase: String,
    pub total: u64,
    pub done: u64,
    /// Momento de arranque, para velocidad y ETA en la barra de progreso.
    pub started: std::time::Instant,
}

impl Job {
    /// Velencia media en unidades/s y tiempo restante estimado.
    /// `None` si aún no hay datos suficientes para estimar nada.
    pub fn speed_and_eta(&self) -> Option<(f32, String)> {
        let elapsed = self.started.elapsed().as_secs_f32().max(0.5);
        if self.total == 0 || self.done == 0 || self.done >= self.total {
            return None;
        }
        let speed = self.done as f32 / elapsed;
        if speed < 0.01 {
            return None;
        }
        let seconds_left = ((self.total - self.done) as f32 / speed).ceil() as u64;
        let eta = if seconds_left >= 90 {
            format!("{} min", seconds_left / 60)
        } else {
            format!("{} s", seconds_left)
        };
        Some((speed, eta))
    }
}

/// Formulario de «Nueva instancia».
pub struct Form {
    pub name: String,
    /// El usuario tocó el nombre: ya no lo sobreescribimos con la sugerencia.
    pub name_edited: bool,
    pub mc: String,
    pub search: String,
    pub loader: LoaderKind,
    /// Id del cargador elegido; vacío = «última estable».
    pub loader_version: String,
    pub loader_versions: Vec<LoaderVersion>,
    pub loader_loading: bool,
    /// Para qué (mc, cargador) se está pidiendo la lista, y así ignorar respuestas viejas.
    pub loader_query: Option<(String, LoaderKind)>,
    /// Versiones de MC que soporta el cargador elegido (`None` = sin datos: la
    /// lista no se filtra). Lo llena `begin_supported_fetch` en segundo plano.
    pub supported_mcs: Option<Vec<String>>,
    pub ram_mb: u32,
    pub width: u32,
    pub height: u32,
    /// Instalar Sodium (solo Fabric): lo baja de Modrinth a mods/ tras crear.
    pub with_sodium: bool,
    /// Perfil de rendimiento elegido: fija RAM y flags de JVM sugeridos.
    pub performance_profile: PerformanceProfile,
}

impl Form {
    fn new(ram_mb: u32) -> Self {
        Self {
            name: String::new(),
            name_edited: false,
            mc: String::new(),
            search: String::new(),
            loader: LoaderKind::Vanilla,
            loader_version: String::new(),
            loader_versions: Vec::new(),
            loader_loading: false,
            loader_query: None,
            supported_mcs: None,
            ram_mb,
            width: DEFAULT_WIDTH,
            height: DEFAULT_HEIGHT,
            with_sodium: false,
            performance_profile: PerformanceProfile::Balanced,
        }
    }
}

impl PerformanceProfile {
    /// Opciones listas para `widgets::segmented`/`segmented_boxed`: todas
    /// habilitadas, con la descripción como nota al pasar el ratón.
    pub fn ui_options() -> [(PerformanceProfile, &'static str, bool, Option<&'static str>); 3] {
        [
            (PROFILES[0], PROFILES[0].label(), true, Some(PROFILES[0].description())),
            (PROFILES[1], PROFILES[1].label(), true, Some(PROFILES[1].description())),
            (PROFILES[2], PROFILES[2].label(), true, Some(PROFILES[2].description())),
        ]
    }
}

/// Estado global de la ventana.
pub struct McLiteApp {
    pub paths: Paths,
    pub config: LauncherConfig,
    pub store: InstanceStore,
    /// Historial de sesiones de juego (persistido en `sessions.json`).
    pub sessions: SessionHistory,
    pub screen: Screen,
    pub selected: Option<String>,
    pub form: Form,
    pub manifest: Option<VersionManifest>,
    pub manifest_loading: bool,
    pub javas: Vec<JavaInstallation>,
    pub javas_loading: bool,
    pub job: Option<Job>,
    pub log: Vec<String>,
    pub status: String,
    pub error: Option<String>,
    /// Borrado en dos pasos: el primer clic rellena esto.
    pub confirm_delete: Option<String>,
    /// Mods de la instancia seleccionada (refrescado al entrar en la sección).
    pub mods_cache: Vec<crate::core::mods::ModEntry>,
    /// Slug al que pertenecen las cachés de mods/shots (evita re-lecturas).
    pub extras_for: Option<String>,
    /// Capturas de la instancia seleccionada (idem) y visor abierto (índice).
    pub shots_cache: Vec<crate::core::shots::Shot>,
    pub shots_texture: Option<(String, egui::TextureHandle)>,
    pub shot_viewer: Option<usize>,
    /// Conexión Discord activa + instante de la sesión en curso.
    pub rpc: Option<crate::core::rpc::DiscordRpc>,
    rpc_started: Option<std::time::Instant>,
    /// Resultado de la última partida (causa del crash, log guardado…).
    pub last_game_exit: Option<crash::GameExit>,
    /// Panel de logs del crash abierto (se abre solo si el juego falla).
    pub crash_open: bool,
    /// Pestaña activa del panel de crash.
    pub crash_tab: usize,
    /// Logs ya leídos de disco, para no releer megas en cada fotograma.
    /// (ruta, ¿por el final?, texto)
    report_cache: Vec<(std::path::PathBuf, bool, String)>,
    /// Instancia que se está editando (Screen::Edit).
    pub editing_slug: Option<String>,
    /// Filtro del buscador de la lista lateral.
    pub sidebar_search: String,
    /// Notificaciones flotantes (éxito/error) con auto-cierre.
    pub toasts: Vec<Toast>,
    /// Transición entre pantallas (0.0 = entra, 1.0 = asentada).
    pub screen_fade: f32,
    /// Pantalla desde la que se viene, para animar la entrada.
    screen_from: Option<Screen>,
    /// Contexto de egui, para repintados dirigidos desde la propia app.
    ui_ctx: Option<egui::Context>,
    /// URL del release con la versión nueva (si el aviso de update disparó).
    pub update_url: Option<String>,
    /// (versión, url) del release disponible, para el botón Actualizar.
    pub update_available: Option<(String, String)>,
    /// El usuario cerró el banner de update del Home (solo esta sesión).
    pub update_banner_dismissed: bool,
    /// Slug de la instancia con el juego corriendo ahora (para Home).
    pub playing: Option<String>,
    /// Splash de arranque animado (logo + puntos; se apaga solo).
    pub splash: bool,
    splash_start: std::time::Instant,
    /// Cuenta Microsoft activa (sesión persistente en msa-session.json).
    pub msa_session: Option<msa::StoredSession>,
    /// Login MSA en curso: código para microsoft.com/link + estado.
    pub msa_login: Option<MsaLogin>,
    /// Señal para cancelar el hilo de login en curso.
    pub msa_cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Sección abierta en Ajustes (acordeón: solo una a la vez).
    pub settings_open: Option<&'static str>,
    /// Sección abierta en formularios Nueva instancia / Editar (acordeón).
    pub form_open: Option<&'static str>,
    /// Fingerprint de la skin aplicada (refrescar la preview en Ajustes).
    pub skin_fingerprint: String,
    /// Canal hacia la GUI; cada envío despierta el repintado.
    tx: MsgTx,
    rx: Receiver<Message>,
}

/// Notificación flotante con auto-cierre.
#[derive(Clone)]
pub struct Toast {
    pub text: String,
    pub kind: ToastKind,
    pub born: std::time::Instant,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ToastKind {
    Ok,
    Error,
}

impl McLiteApp {
    /// Guarda el contexto de egui (no hace falta ya que `MsgTx` lo lleva,
    /// pero conserva la puerta para futuros usos de repintado dirigido).
    pub fn set_ui_ctx(&mut self, ctx: egui::Context) {
        self.ui_ctx = Some(ctx);
    }

    /// Cancela el login de Microsoft en curso (el hilo sale en su próximo sondeo).
    pub(crate) fn msa_cancel_login(&mut self) {
        self.msa_cancel
            .store(true, std::sync::atomic::Ordering::Relaxed);
        self.msa_login = None;
    }

    // ── Fase 2: mods ────────────────────────────────────────────────────────

    /// Refresca la caché de mods y capturas de la instancia seleccionada.
    pub(crate) fn refresh_instance_extras(&mut self) {
        self.extras_for = self.selected.clone();
        self.mods_cache = self
            .selected
            .as_deref()
            .and_then(|slug| self.store.find(slug))
            .map(|instance| {
                crate::core::mods::list(&instance.game_dir(&self.paths)).unwrap_or_default()
            })
            .unwrap_or_default();
        self.shots_cache = self
            .selected
            .as_deref()
            .and_then(|slug| self.store.find(slug))
            .map(|instance| {
                crate::core::shots::list(&instance.game_dir(&self.paths)).unwrap_or_default()
            })
            .unwrap_or_default();
    }

    fn with_mod(
        &mut self,
        file_name: &str,
        action: fn(&std::path::Path, &str) -> crate::Result<()>,
        ok: &str,
    ) {
        let Some(slug) = self.selected.clone() else {
            return;
        };
        let Some(instance) = self.store.find(&slug) else {
            return;
        };
        let game_dir = instance.game_dir(&self.paths);
        match action(&game_dir, file_name) {
            Ok(()) => {
                self.notify(ok, ToastKind::Ok);
            }
            Err(err) => self.error = Some(err.to_string()),
        }
        self.refresh_instance_extras();
    }

    pub(crate) fn mod_enable(&mut self, file_name: &str) {
        self.with_mod(file_name, crate::core::mods::enable, "Mod activado");
    }

    pub(crate) fn mod_disable(&mut self, file_name: &str) {
        self.with_mod(file_name, crate::core::mods::disable, "Mod desactivado");
    }

    pub(crate) fn mod_delete(&mut self, file_name: &str) {
        self.with_mod(file_name, crate::core::mods::delete, "Mod borrado");
    }

    // ── Fase 3: capturas ───────────────────────────────────────────────────

    pub(crate) fn shot_delete(&mut self, index: usize) {
        if let Some(shot) = self.shots_cache.get(index) {
            if let Err(err) = crate::core::shots::delete(&shot.path) {
                self.error = Some(err.to_string());
            }
        }
        self.shot_viewer = None;
        self.shots_texture = None;
        self.refresh_instance_extras();
    }

    // ── Fase 4: backups ────────────────────────────────────────────────────

    /// Exporta la instancia seleccionada a un .zip junto al exe (Job con barra).
    pub(crate) fn start_backup_export(&mut self) {
        if self.job.is_some() {
            self.notify("Espera a que termine lo que está en curso", ToastKind::Error);
            return;
        }
        let Some(slug) = self.selected.clone() else {
            return;
        };
        let Some(instance) = self.store.find(&slug).cloned() else {
            return;
        };
        let file_name = crate::core::backup::suggested_file_name(&instance.name);
        let dest = self
            .paths
            .root()
            .join("backups")
            .join(&file_name);
        let manifest = crate::core::backup::BackupManifest {
            format: 1,
            name: instance.name.clone(),
            mc_version: instance.mc_version.clone(),
            loader: format!("{:?}", instance.loader).to_lowercase(),
            loader_version: instance.loader_version.clone(),
            created: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0),
        };
        let game_dir = instance.game_dir(&self.paths);
        let tx = self.tx.clone();
        self.job = Some(Job {
            label: format!("Exportando {}", instance.name),
            phase: "Empaquetando".into(),
            total: 0,
            done: 0,
            started: std::time::Instant::now(),
        });
        std::thread::spawn(move || {
            let result =
                crate::core::backup::export(&game_dir, &manifest, &dest).map(|count| count);
            match result {
                Ok(_) => tx.send(Message::BackupDone(dest.display().to_string())),
                Err(err) => tx.send(Message::Failed(err.to_string())),
            }
        });
    }

    /// Importa un backup arrastrado: crea la instancia y extrae sus datos.
    pub(crate) fn import_backup_from_file(&mut self, path: std::path::PathBuf) {
        if self.job.is_some() {
            self.notify("Espera a que termine lo que está en curso", ToastKind::Error);
            return;
        }
        let info = match crate::core::backup::inspect(&path) {
            Ok(info) => info,
            Err(err) => {
                self.error = Some(err.to_string());
                return;
            }
        };
        // Nombre único basado en el del backup.
        let mut name = info.manifest.name.clone();
        if self.store.instances.iter().any(|i| i.name == name) {
            name = format!("{} (restaurada)", name);
        }
        let kind = crate::loaders::LoaderKind::parse(&info.manifest.loader)
            .unwrap_or(crate::loaders::LoaderKind::Vanilla);
        let mut instance = crate::core::instance::Instance::new(
            &name,
            &info.manifest.mc_version,
            kind,
        );
        instance.loader_version = info.manifest.loader_version.clone();
        let slug = match self.store.add(instance.clone(), &self.paths) {
            Ok(slug) => slug,
            Err(err) => {
                self.error = Some(err.to_string());
                return;
            }
        };
        let game_dir = instance.game_dir(&self.paths);
        let tx = self.tx.clone();
        self.job = Some(Job {
            label: format!("Restaurando {}", name),
            phase: "Extrayendo".into(),
            total: 0,
            done: 0,
            started: std::time::Instant::now(),
        });
        std::thread::spawn(move || {
            match crate::core::backup::import(&path, &game_dir) {
                Ok(_) => tx.send(Message::BackupImported(slug)),
                Err(err) => tx.send(Message::Failed(err.to_string())),
            }
        });
    }

    /// Arranca el login con cuenta Microsoft (device code) en un hilo de fondo.
    pub(crate) fn msa_begin_login(&mut self) {
        if self.msa_login.is_some() {
            return;
        }
        let Some(client_id) = self.config.msa_client_id.clone() else {
            self.error = Some(
                "Falta el Client ID de Azure: ver docs/MICROSOFT-ACCOUNT.md".to_string(),
            );
            return;
        };
        let tx = self.tx.clone();
        let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        self.msa_cancel = cancel.clone();
        std::thread::spawn(move || {
            let http = HttpClient::new();
            let device = match msa::begin_device_flow(&http, &client_id) {
                Ok(device) => device,
                Err(err) => {
                    tx.send(Message::MsaDone {
                        result: Err(err.to_string()),
                    });
                    return;
                }
            };
            tx.send(Message::MsaCode { code: device.clone() });
            loop {
                if cancel.load(std::sync::atomic::Ordering::Relaxed) {
                    return;
                }
                match msa::poll_once(&http, &client_id, &device) {
                    Ok(msa::PollOutcome::Pending) => continue,
                    Ok(msa::PollOutcome::Done(account)) => {
                        tx.send(Message::MsaDone {
                            result: Ok(msa::StoredSession::from_account(&account)),
                        });
                        return;
                    }
                    Ok(msa::PollOutcome::Abandoned) => {
                        tx.send(Message::MsaDone {
                            result: Err("código caducado o acceso denegado".into()),
                        });
                        return;
                    }
                    Ok(msa::PollOutcome::Failed(msg)) => {
                        tx.send(Message::MsaDone { result: Err(msg) });
                        return;
                    }
                    Err(err) => {
                        tx.send(Message::MsaDone { result: Err(err.to_string()) });
                        return;
                    }
                }
            }
        });
    }

    /// Comprueba en GitHub si hay release nueva (silencioso si falla o si el
    /// usuario lo apaga). Guarda los datos para el botón Actualizar.
    pub(crate) fn check_for_update(&mut self) {
        if !self.config.check_updates {
            return;
        }
        let tx = self.tx.clone();
        let current = LAUNCHER_VERSION.to_string();
        std::thread::spawn(move || {
            let http = HttpClient::new();
            let Some(release) = updater::latest_release(&http) else {
                return; // sin red o release sin assets: nada que decir
            };
            if updater::version_is_newer(&release.version, &current) {
                tx.send(Message::UpdateAvailable {
                    version: release.version,
                    url: release.html_url,
                });
            }
        });
    }

    /// Descarga + verifica el exe nuevo y prepara el swap. Un `job` normal
    /// con barra; al verificar, mensaje de reinicio.
    pub(crate) fn start_update(&mut self) {
        if self.job.is_some() {
            return;
        }
        let Some((version, _url)) = self.update_available.clone() else {
            return;
        };
        let tx = self.tx.clone();
        let paths = self.paths.clone();

        self.job = Some(Job {
            label: "Actualizando McLite".into(),
            phase: "Descargando".into(),
            total: 0,
            done: 0,
            started: std::time::Instant::now(),
        });
        // El aviso se retira YA: sin esto se podría dar Actualizar otra vez
        // mientras descarga, o reactivarse al volver del reinicio.
        self.update_available = None;
        self.error = None;

        std::thread::spawn(move || {
            let http = HttpClient::new();
            let progress = Progress::new(GuiSink::new(tx.clone()));
            let result = (|| -> Result<(), crate::Error> {
                progress.phase("Consultando el release");
                let Some(release) = updater::latest_release(&http) else {
                    return Err(crate::Error::Unsupported(
                        "no pude leer el último release de GitHub".into(),
                    ));
                };
                progress.phase("Descargando la versión nueva");
                let new_exe = updater::download_update(&http, &paths, &release)?;
                progress.phase("Colocando el exe nuevo");
                updater::apply_swap(&new_exe)?;
                Ok(())
            })();
            match result {
                Ok(()) => {
                    // El helper (.bat) toma el control: espera el cierre de esta
                    // ventana, instala el exe nuevo y ARRANCA McLite él mismo.
                    // Aquí solo avisamos y salimos limpio.
                    logging::info("actualización lista: cerrando para que el helper instale y reinicie");
                    tx.send(Message::UpdateReady);
                    std::thread::sleep(std::time::Duration::from_millis(600));
                    std::process::exit(0);
                }
                Err(err) => tx.send(Message::Failed(err.to_string())),
            }
        });
        let _ = version; // el label ya lo lleva el Job
    }

    /// Muestra una notificación flotante (dura ~4 s, máximo 3 apiladas).
    pub fn notify(&mut self, text: impl Into<String>, kind: ToastKind) {
        self.toasts.push(Toast {
            text: text.into(),
            kind,
            born: std::time::Instant::now(),
        });
        if self.toasts.len() > 3 {
            let overflow = self.toasts.len() - 3;
            self.toasts.drain(..overflow); // los más viejos fuera
        }
    }

    /// Dibuja las notificaciones flotantes, apiladas arriba a la derecha.
    pub fn show_toasts(&mut self, ctx: &egui::Context) {
        self.toasts.retain(|toast| toast.born.elapsed().as_secs_f32() < 4.0);
        if self.toasts.is_empty() {
            return;
        }
        let toasts = self.toasts.clone();
        let update_url = self.update_url.clone();
        let mut open_update = false;
        // Cada toast en su propio Area anclado, desplazado hacia abajo por índice.
        for (index, toast) in toasts.iter().enumerate() {
            let (color, icon) = match toast.kind {
                ToastKind::Ok => (theme::accent(), "✔"),
                ToastKind::Error => (theme::DANGER, "⚠"),
            };
            // Alpha de entrada/salida (primeros/últimos 0,4 s de vida).
            let age = toast.born.elapsed().as_secs_f32();
            let alpha = ((age / 0.4).min(1.0) * ((4.0 - age) / 0.4).min(1.0)).clamp(0.05, 1.0);
            egui::Area::new(egui::Id::new("toast").with(index))
                .anchor(egui::Align2::RIGHT_TOP, [-16.0, 16.0 + 12.0 * index as f32])
                .order(egui::Order::Foreground)
                .show(ctx, |ui| {
                    ui.visuals_mut().override_text_color = Some(egui::Color32::WHITE);
                    egui::Frame::new()
                        .fill(theme::CARD_ELEVATED.gamma_multiply(alpha))
                        .stroke(egui::Stroke::new(1.0_f32, color.gamma_multiply(alpha)))
                        .corner_radius(egui::CornerRadius::same(10))
                        .inner_margin(egui::Margin::symmetric(12, 7))
                        .show(ui, |ui| {
                            ui.set_min_width(240.0);
                            ui.horizontal(|ui| {
                                ui.label(egui::RichText::new(icon).color(color).size(14.0));
                                ui.label(egui::RichText::new(&toast.text).color(theme::TEXT));
                            });
                            // Toast de update: botón directo a la página del release.
                            if toast.text.contains("Nueva versión") {
                                if let Some(url) = &update_url {
                                    if ui.small_button("Descargar").clicked() {
                                        let _ = url.clone();
                                        open_update = true;
                                    }
                                }
                            }
                        });
                });
        }
        if open_update {
            if let Some(url) = &self.update_url {
                let _ = std::process::Command::new("cmd")
                    .args(["/C", "start", "", url])
                    .spawn();
            }
        }
    }
}

impl McLiteApp {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        // El acento se fija antes de aplicar el tema para que todo nazca del color elegido.
        let paths_probe = Paths::discover()
            .unwrap_or_else(|_| Paths::with_root(std::env::temp_dir().join("mclite")));
        let config_probe = LauncherConfig::load(&paths_probe);
        theme::set_accent(theme::Accent::from_key(
            config_probe.accent.as_deref().unwrap_or("green"),
        ));

        theme::apply(&cc.egui_ctx);
        // Iconos remotos (packs .mrpack): carga por URL en segundo plano.
        egui_extras::install_image_loaders(&cc.egui_ctx);

        let paths = paths_probe;
        // La sesión de Microsoft se lee antes de mover `paths` al struct.
        let msa_session = msa::load_session(&paths);
        logging::init(&paths);
        logging::info("arranque del launcher");
        logging::info(&format!("carpeta de datos: {}", paths.root().display()));
        // ¿El exe se ejecutó desde otra carpeta y la config "no está"? Migrar.
        if let Some(from) = crate::core::config::migrate_previous(&paths) {
            logging::info(&format!("config importada de {from}"));
        }
        let config = LauncherConfig::load(&paths);
        let store = InstanceStore::load(&paths);
        let sessions = SessionHistory::load(&paths);
        // Reabrir la última instancia seleccionada (si sigue existiendo).
        let selected = config
            .last_instance
            .clone()
            .filter(|slug| store.find(slug).is_some())
            .or_else(|| {
                store
                    .instances
                    .first()
                    .map(|instance| instance.slug.clone())
            });
        let (raw_tx, rx) = channel();
        // Todos los hilos envían por aquí: cada send despierta la GUI.
        let tx = MsgTx(
            raw_tx,
            cc.egui_ctx.clone(),
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        );

        let mut app = Self {
            paths,
            form: Form::new(config.clamped_ram()),
            config,
            store,
            sessions,
            screen: Screen::Home,
            selected,
            manifest: None,
            manifest_loading: true,
            javas: Vec::new(),
            javas_loading: false,
            job: None,
            log: Vec::new(),
            status: "Listo".to_string(),
            error: None,
            confirm_delete: None,
            last_game_exit: None,
            crash_open: false,
            crash_tab: 0,
            report_cache: Vec::new(),
            editing_slug: None,
            sidebar_search: String::new(),
            toasts: Vec::new(),
            screen_fade: 1.0,
            screen_from: None,
            ui_ctx: None,
            update_url: None,
            update_available: None,
            update_banner_dismissed: false,
            playing: None,
            mods_cache: Vec::new(),
            extras_for: None,
            shots_cache: Vec::new(),
            shots_texture: None,
            shot_viewer: None,
            rpc: None,
            rpc_started: None,
            splash: true,
            splash_start: std::time::Instant::now(),
            msa_session,
            msa_login: None,
            msa_cancel: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            settings_open: None,
            form_open: None,
            skin_fingerprint: String::new(),
            tx,
            rx,
        };
        // El manifiesto baja en un hilo: su MsgTx ya despierta la GUI al llegar.
        app.load_manifest();
        updater::cleanup_old(app.config.keep_old_secs);
        app.check_for_update();
        app.migrate_optifine_to_latest();
        app
    }

    // ── Mensajes ─────────────────────────────────────────────────────────────

    fn drain(&mut self) {
        while let Ok(message) = self.rx.try_recv() {
            self.handle(message);
        }
    }

    fn handle(&mut self, message: Message) {
        match message {
            Message::Progress(event) => {
                let mut pending_log: Option<String> = None;
                if let Some(job) = self.job.as_mut() {
                    match event {
                        ProgressEvent::Phase(phase) => {
                            job.phase = phase;
                            job.done = 0;
                            job.total = 0;
                        }
                        ProgressEvent::Total(total) => job.total = total,
                        ProgressEvent::Advance(step) => {
                            job.done = job.done.saturating_add(step);
                        }
                        ProgressEvent::Message(line) => pending_log = Some(line),
                    }
                } else if let ProgressEvent::Message(line) = event {
                    pending_log = Some(line);
                }
                if let Some(line) = pending_log {
                    self.push_log(line);
                }
            }
            Message::Manifest(manifest) => {
                self.manifest_loading = false;
                if self.form.mc.is_empty() {
                    self.form.mc = manifest.latest.release.clone();
                    if !self.form.name_edited {
                        self.form.name =
                            Instance::suggested_name(self.form.loader, &self.form.mc);
                    }
                }
                self.error = None;
                self.status = "Manifiesto de versiones al día".to_string();
                self.manifest = Some(manifest);
            }
            Message::ManifestFailed(message) => {
                self.manifest_loading = false;
                self.error = Some(format!("No pude cargar el manifiesto: {message}"));
            }
            Message::LoaderVersions { mc, kind, result } => {
                let is_current = matches!(
                    &self.form.loader_query,
                    Some((current_mc, current_kind))
                        if *current_mc == mc && *current_kind == kind
                );
                if !is_current {
                    return;
                }
                self.form.loader_loading = false;
                match result {
                    Ok(versions) => self.form.loader_versions = versions,
                    Err(message) => self.error = Some(message),
                }
            }
            Message::Javas(found) => {
                self.javas = found;
                self.javas_loading = false;
                self.status = "Java detectados".to_string();
            }
            Message::SupportedMcs(list) => {
                // Si la versión elegida no tiene soporte en este cargador, salta a
                // la más reciente que sí (por orden del manifiesto, que es el orden
                // real de lanzamiento). Evita el «crear y que reviente después».
                if let Some(supported) = &list {
                    if !supported.iter().any(|id| id == &self.form.mc) {
                        let newest = self
                            .manifest
                            .as_ref()
                            .and_then(|manifest| {
                                manifest
                                    .versions
                                    .iter()
                                    .map(|entry| &entry.id)
                                    .find(|id| supported.contains(id))
                                    .cloned()
                            })
                            .or_else(|| supported.first().cloned());
                        if let Some(newest) = newest {
                            self.form.mc = newest;
                            if !self.form.name_edited {
                                self.form.name = Instance::suggested_name(
                                    self.form.loader,
                                    &self.form.mc,
                                );
                            }
                            self.begin_loader_fetch();
                        }
                    }
                }
                self.form.supported_mcs = list;
            }
            Message::JobDone(status) => {
                self.job = None;
                self.status = status.clone();
                self.notify(status, ToastKind::Ok);
            }
            Message::MigrateOptifine { slug, latest } => {
                // La versión a mano del usuario no se toca; solo si difiere de la
                // última de verdad se reinstalla (mods y mundos se quedan).
                let Some(instance) = self.store.find(&slug) else {
                    return;
                };
                let current = instance.loader_version.clone().unwrap_or_default();
                let Some(latest) = latest.filter(|value| *value != current) else {
                    logging::info(&format!(
                        "migración OptiFine: {slug} ya tenía la última ({current})"
                    ));
                    return;
                };
                let name = instance.name.clone();
                let mc = instance.mc_version.clone();
                if self.job.is_some() {
                    // Hay otra instalación en curso: no se puede encolar, la
                    // dejamos como está (el usuario puede reinstalar a mano).
                    logging::warn(&format!(
                        "migración OptiFine: {slug} pendiente, había un trabajo en curso"
                    ));
                    return;
                }
                self.status = format!("OptiFine {current} → {latest} en «{name}»");
                self.notify(
                    format!("OptiFine actualizado a {latest} (la última)",),
                    ToastKind::Ok,
                );
                self.start_install(
                    format!("OptiFine {latest}: {name}"),
                    LoaderKind::OptiFine,
                    mc,
                    Some(latest),
                    slug,
                    false,
                );
            }
            Message::PackInstalled(slug) => {
                self.job = None;
                // La instancia se creó en el hilo de instalación: recargar el
                // índice para que aparezca YA en la lista, sin reiniciar.
                self.store = InstanceStore::load(&self.paths);
                self.selected = Some(slug);
                self.screen = Screen::Home;
                self.status = "Modpack instalado: listo para JUGAR".to_string();
                self.notify("Modpack instalado", ToastKind::Ok);
            }
            Message::GameExit(result) => {
                self.job = None;
                self.playing = None;
                // Ya no hay nadie escribiendo: los logs vuelven a despertar la GUI.
                self.tx.set_quiet(false);
                // Limpiar la presencia de Discord (si hubo conexión).
                if let Some(mut rpc) = self.rpc.take() {
                    let _ = rpc.clear();
                }
                self.rpc_started = None;
                // La ventana se había ido a segundo plano al lanzar: vuelve al
                // frente, que aquí es donde hace falta (más aún si hubo crash).
                self.restore_window();
                if result.ok {
                    self.status = format!("El juego terminó con código {}", result.code);
                } else {
                    self.status = "El juego se cerró inesperadamente".to_string();
                    self.error = Some(
                        result
                            .cause
                            .clone()
                            .unwrap_or_else(|| format!("código de salida {}", result.code)),
                    );
                    // Los logs del fallo, delante de la cara: sin buscarlos a mano.
                    if self.config.crash_logs_auto {
                        self.open_crash_panel();
                    }
                }
                self.last_game_exit = Some(result);
            }
            Message::Failed(message) => {
                self.job = None;
                self.error = Some(message.clone());
                self.notify(format!("Error: {message}"), ToastKind::Error);
            }
            Message::Played { slug } => {
                if let Some(instance) = self
                    .store
                    .instances
                    .iter_mut()
                    .find(|instance| instance.slug == slug)
                {
                    instance.last_played = Some(now());
                }
                let _ = self.store.save(&self.paths);
            }
            Message::Playing { slug } => {
                self.playing = Some(slug.clone());
                // El lanzamiento terminó: fuera la barra de progreso (si no, el
                // launcher seguiría repintándose a 30 fps toda la partida).
                self.job = None;
                // Y al segundo plano, consumiendo lo mínimo.
                self.tx.set_quiet(true);
                if self.config.minimize_on_play {
                    self.minimize_window();
                }
                // Discord RPC: presencia al arrancar la partida (silencioso si
                // no hay Discord o falla el pipe).
                if self.config.discord_rpc {
                    let version = self
                        .store
                        .find(&slug)
                        .map(|instance| instance.mc_version.clone())
                        .unwrap_or_default();
                    match crate::core::rpc::DiscordRpc::connect() {
                        Ok(Some(mut rpc)) => {
                            let started = std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .map(|d| d.as_secs() as i64)
                                .unwrap_or(0);
                            let _ = rpc.set_activity(
                                &format!("Minecraft {version}"),
                                "con McLite",
                                Some(started),
                            );
                            self.rpc = Some(rpc);
                            self.rpc_started = Some(std::time::Instant::now());
                        }
                        Ok(None) => {} // Discord no corre: nada que hacer
                        Err(err) => {
                            logging::warn(&format!("Discord RPC: {err}"));
                        }
                    }
                }
            }
            Message::PlaySession { slug, secs } => {
                let mc_version = self
                    .store
                    .find(&slug)
                    .map(|instance| instance.mc_version.clone())
                    .unwrap_or_default();
                if let Some(instance) = self
                    .store
                    .instances
                    .iter_mut()
                    .find(|instance| instance.slug == slug)
                {
                    instance.playtime_secs = Some(instance.playtime_secs.unwrap_or(0) + secs);
                }
                let _ = self.store.save(&self.paths);
                // Historial: una entrada por partida (fecha, versión, duración).
                self.sessions.record(&slug, &mc_version, &now(), secs);
                let _ = self.sessions.save(&self.paths);
            }
            Message::MsaCode { code } => {
                self.msa_login = Some(MsaLogin {
                    user_code: code.user_code.clone(),
                    verify_url: code.verify_url.clone(),
                    url_with_code: code.url_with_code(),
                });
                self.status = format!("Código para Microsoft: {}", code.user_code);
            }
            Message::MsaDone { result } => {
                self.msa_login = None;
                match result {
                    Ok(session) => {
                        self.notify(
                            format!("Sesión iniciada como {}", session.username),
                            ToastKind::Ok,
                        );
                        self.msa_session = Some(session);
                    }
                    Err(err) => {
                        self.notify(format!("No se pudo iniciar sesión: {err}"), ToastKind::Error);
                    }
                }
            }
            Message::BackupDone(dest) => {
                self.job = None;
                self.notify(
                    format!("Copia lista: {dest}"),
                    ToastKind::Ok,
                );
                self.status = format!("Backup exportado a {dest}");
            }
            Message::BackupImported(slug) => {
                self.job = None;
                let _ = self.store.save(&self.paths);
                self.notify("Copia restaurada: dale Reparar para bajar el juego base", ToastKind::Ok);
                self.status = "Backup restaurado".to_string();
                self.selected = Some(slug);
                self.screen = Screen::Home;
                self.refresh_instance_extras();
            }
            Message::UpdateAvailable { version, url } => {
                self.status = format!("McLite {version} disponible");
                self.notify(
                    format!("Nueva versión {version} disponible"),
                    ToastKind::Ok,
                );
                self.update_available = Some((version, url));
            }
            Message::UpdateReady => {
                self.job = None;
                self.notify("Actualizado: reiniciando la versión nueva…", ToastKind::Ok);
            }
            Message::SkinResolved(bytes) => {
                self.job = None;
                self.apply_skin_bytes(bytes);
            }
            Message::Log(line) => self.push_log(line),
        }
    }

    /// Añade una línea al log sin dejar crecer la lista sin límite.
    fn push_log(&mut self, line: String) {
        const MAX_LINES: usize = 400;
        // Una palabra larga sin espacios no parte: con mucho más que esto, el
        // ScrollArea central se ensancha y se sale de la ventana.
        const MAX_CHARS: usize = 120;

        let line = if line.chars().count() > MAX_CHARS {
            let cut: String = line.chars().take(MAX_CHARS).collect();
            format!("{cut}…")
        } else {
            line
        };
        self.log.push(line);
        if self.log.len() > MAX_LINES {
            let overflow = self.log.len() - MAX_LINES;
            self.log.drain(..overflow);
        }
    }

    // ── Ventana: segundo plano y panel de crash ──────────────────────────────

    /// Manda la ventana a la barra de tareas mientras el juego corre.
    pub(crate) fn minimize_window(&self) {
        self.tx
            .1
            .send_viewport_cmd(egui::ViewportCommand::Minimized(true));
    }

    /// Recupera la ventana al terminar la partida (y le devuelve el foco).
    pub(crate) fn restore_window(&self) {
        self.tx
            .1
            .send_viewport_cmd(egui::ViewportCommand::Minimized(false));
        self.tx.1.send_viewport_cmd(egui::ViewportCommand::Focus);
    }

    /// Abre el panel con los logs del último fallo.
    pub(crate) fn open_crash_panel(&mut self) {
        self.report_cache.clear();
        self.crash_tab = 0;
        self.crash_open = true;
    }

    /// Texto de un log, ya recortado y cacheado (no se relee en cada fotograma).
    /// `tail` = interesa el final del fichero (sesión, mods, latest.log).
    pub(crate) fn report_text(&mut self, path: &std::path::Path, tail: bool) -> String {
        if let Some((_, _, text)) = self
            .report_cache
            .iter()
            .find(|(cached, cached_tail, _)| cached == path && *cached_tail == tail)
        {
            return text.clone();
        }
        let text = read_report(path, tail);
        // El panel enseña un fichero a la vez: con dos cachés por ruta sobra.
        self.report_cache.retain(|(cached, _, _)| cached != path);
        self.report_cache.push((path.to_path_buf(), tail, text.clone()));
        text
    }

    // ── Navegación ───────────────────────────────────────────────────────────

    pub(crate) fn open_new(&mut self) {
        self.screen = Screen::New;
        self.confirm_delete = None;
        self.form.name_edited = false;
        if !self.form.mc.is_empty() {
            self.form.name = Instance::suggested_name(self.form.loader, &self.form.mc);
        }
        if self.form.loader != LoaderKind::Vanilla && self.form.supported_mcs.is_none() {
            self.begin_supported_fetch();
        }
    }

    // ── Manifiesto ───────────────────────────────────────────────────────────

    fn load_manifest(&self) {
        let tx = self.tx.clone();
        let paths = self.paths.clone();
        std::thread::spawn(move || {
            let http = HttpClient::new();
            match install::fetch_manifest(&http, &paths) {
                Ok(manifest) => {
                    tx.send(Message::Manifest(manifest));
                }
                Err(err) => {
                    tx.send(Message::ManifestFailed(err.to_string()));
                }
            }
        });
    }

    pub(crate) fn retry_manifest(&mut self) {
        if self.manifest_loading {
            return;
        }
        self.manifest_loading = true;
        self.error = None;
        self.load_manifest();
    }

    /// Pregunta al cargador qué versiones de MC soporta (hilo de fondo).
    pub(crate) fn begin_supported_fetch(&mut self) {
        let kind = self.form.loader;
        if kind == LoaderKind::Vanilla {
            self.form.supported_mcs = None;
            return;
        }
        let paths = self.paths.clone();
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let http = HttpClient::new();
            let progress = Progress::none();
            let ctx = LoaderCtx {
                http: &http,
                paths: &paths,
                progress: &progress,
                filter: VersionFilter::default(),
            };
            let supported = loaders::supported_mcs(&ctx, kind);
            tx.send(Message::SupportedMcs(supported));
        });
    }

    // ── Versiones del cargador ───────────────────────────────────────────────

    pub(crate) fn begin_loader_fetch(&mut self) {
        let mc = self.form.mc.clone();
        let kind = self.form.loader;
        if mc.is_empty() || kind == LoaderKind::Vanilla || !kind.is_implemented() {
            self.form.loader_loading = false;
            return;
        }
        if self.form.loader_query == Some((mc.clone(), kind)) {
            // Ya se está pidiendo (o ya se pidió): no repetir en bucle.
            return;
        }
        self.form.loader_query = Some((mc.clone(), kind));
        self.form.loader_versions.clear();
        self.form.loader_version.clear();
        self.form.loader_loading = true;

        let paths = self.paths.clone();
        let filter = self.config.version_filter();
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let http = HttpClient::new();
            let progress = Progress::none();
            let ctx = LoaderCtx {
                http: &http,
                paths: &paths,
                progress: &progress,
                filter,
            };
            let result = loaders::get(kind)
                .list_versions(&ctx, &mc)
                .map_err(|err| err.to_string());
            tx.send(Message::LoaderVersions { mc, kind, result });
        });
    }

    /// Rellena el formulario de edición con la instancia seleccionada.
    pub(crate) fn open_edit(&mut self, slug: &str) {
        let Some(instance) = self.store.find(slug).cloned() else {
            return;
        };
        self.screen = Screen::Edit;
        self.confirm_delete = None;
        self.form.name = instance.name.clone();
        self.form.name_edited = true;
        self.form.mc = instance.mc_version.clone();
        self.form.loader = instance.loader;
        self.form.loader_version = instance.loader_version.clone().unwrap_or_default();
        self.form.loader_versions.clear();
        self.form.loader_query = None;
        self.form.supported_mcs = None;
        self.form.performance_profile = instance.performance_profile;
        self.editing_slug = Some(slug.to_string());
        if instance.loader != LoaderKind::Vanilla {
            self.begin_loader_fetch();
        }
    }

    /// Guarda los cambios del formulario de edición sobre la instancia.
    /// Si cambió versión/cargador, relanza la instalación (mods y mundos se quedan).
    pub(crate) fn save_edit(&mut self) {
        let Some(slug) = self.editing_slug.clone() else {
            return;
        };
        let name = self.form.name.trim().to_string();
        if name.is_empty() || self.form.mc.is_empty() {
            self.error = Some("Nombre y versión de Minecraft no pueden quedar vacíos.".into());
            return;
        }
        let loader_version = match self.chosen_loader_version() {
            Ok(value) => value,
            Err(message) => {
                self.error = Some(message);
                return;
            }
        };

        let Some(instance) = self.store.instances.iter_mut().find(|i| i.slug == slug) else {
            return;
        };
        instance.name = name.clone();
        instance.mc_version = self.form.mc.clone();
        instance.loader = self.form.loader;
        instance.loader_version = loader_version.clone();
        instance.ram_mb = self.form.ram_mb;
        instance.width = self.form.width;
        instance.height = self.form.height;
        instance.performance_profile = self.form.performance_profile;
        if let Err(err) = self.store.save(&self.paths) {
            self.error = Some(err.to_string());
            return;
        }
        self.screen = Screen::Home;
        self.status = format!("«{name}» actualizada");

        // Reinstalar si cambió la versión o el cargador (repone lo que falte).
        self.start_install(
            format!("Actualizando {name}"),
            self.form.loader,
            self.form.mc.clone(),
            loader_version,
            slug,
            false,
        );
    }

    /// Instala Sodium en una instancia Fabric que ya existe.
    pub(crate) fn add_sodium(&mut self, slug: &str) {
        if self.job.is_some() {
            return;
        }
        let Some(instance) = self.store.find(slug).cloned() else {
            return;
        };
        if instance.loader != LoaderKind::Fabric {
            self.error = Some("Sodium solo aplica a instancias de Fabric.".into());
            return;
        }
        let paths = self.paths.clone();
        let tx = self.tx.clone();
        let game_dir = instance.game_dir(&paths);
        let mc = instance.mc_version.clone();

        self.job = Some(Job {
            label: "Sodium".into(),
            phase: "Buscando la versión".into(),
            total: 0,
            done: 0,
            started: std::time::Instant::now(),
        });
        self.error = None;

        std::thread::spawn(move || {
            let http = HttpClient::new();
            let progress = Progress::new(GuiSink::new(tx.clone()));
            let result = (|| -> Result<String, crate::Error> {
                let Some(sodium) = crate::core::sodium::latest_for(&http, &mc)? else {
                    return Ok(format!("Sodium aún no soporta Minecraft {mc}"));
                };
                let jar = crate::core::sodium::install(&http, &sodium, &game_dir, &progress)?;
                Ok(format!(
                    "Sodium {} instalado: {}",
                    sodium.version_number,
                    jar.file_name().unwrap_or_default().to_string_lossy()
                ))
            })();
            match result {
                Ok(status) => {
                    tx.send(Message::JobDone(status));
                }
                Err(err) => {
                    tx.send(Message::Failed(err.to_string()));
                }
            }
        });
    }

    /// Versión del cargador elegida (o la última estable de la lista).
    fn chosen_loader_version(&self) -> Result<Option<String>, String> {
        if self.form.loader == LoaderKind::Vanilla {
            return Ok(None);
        }
        if !self.form.loader.is_implemented() {
            return Err(format!(
                "{} todavía no está implementado (fases 4 y 5).",
                self.form.loader.label()
            ));
        }
        if !self.form.loader_version.is_empty() {
            return Ok(Some(self.form.loader_version.clone()));
        }
        if self.form.loader_loading {
            return Err("Espera a que carguen las versiones del cargador.".to_string());
        }
        // «La última»: primera build final de la lista (el propio cargador ya la
        // ordena más nuevo primero y aparta las previews al final).
        let chosen = self
            .form
            .loader_versions
            .iter()
            .find(|version| version.stable)
            .or_else(|| self.form.loader_versions.first())
            .ok_or_else(|| {
                format!(
                    "{} no publica versiones para Minecraft {}.",
                    self.form.loader.label(),
                    self.form.mc
                )
            })?;
        Ok(Some(chosen.id.clone()))
    }

    /// Migración 0.9.6: hasta ahora «la última» de OptiFine era la primera entrada
    /// de BMCLAPI, que a veces es una serie vieja (en 1.20.1 instalaba I5 existiendo
    /// I6) y las previews iban mezcladas como estables. Una única vez, se consulta
    /// BMCLAPI y las instancias que no tengan la última de verdad se reinstallan.
    /// Las que el usuario eligió a mano no se tocan.
    fn migrate_optifine_to_latest(&mut self) {
        if self.config.optifine_migrated {
            return;
        }
        // Marca YA: si el proceso muere a mitad, no se reintenta (peor sería
        // reinstallar en cada arranque).
        self.config.optifine_migrated = true;
        if self.config.save(&self.paths).is_err() {
            return;
        }
        let targets: Vec<(String, String)> = self
            .store
            .instances
            .iter()
            .filter(|instance| instance.loader == LoaderKind::OptiFine)
            .map(|instance| (instance.slug.clone(), instance.mc_version.clone()))
            .collect();
        if targets.is_empty() {
            return;
        }
        logging::info(&format!(
            "migración OptiFine: comprobando {} instancia(s)",
            targets.len()
        ));
        let tx = self.tx.clone();
        let paths = self.paths.clone();
        let filter = self.config.version_filter();
        std::thread::spawn(move || {
            let http = HttpClient::new();
            let progress = Progress::new(GuiSink::new(tx.clone()));
            let ctx = loaders::LoaderCtx {
                http: &http,
                paths: &paths,
                progress: &progress,
                filter,
            };
            let loader = loaders::get(LoaderKind::OptiFine);
            for (slug, mc) in targets {
                let latest = loader
                    .list_versions(&ctx, &mc)
                    .ok()
                    .and_then(|versions| versions.into_iter().find(|v| v.stable))
                    .map(|v| v.id);
                tx.send(Message::MigrateOptifine { slug, latest });
            }
        });
    }

    // ── Trabajos ─────────────────────────────────────────────────────────────

    /// Instala un .mrpack arrastrado a la ventana: crea la instancia, prepara el
    /// juego base (loader + MC del índice) y baja mods + overrides del pack.
    pub(crate) fn start_pack_install_from_file(&mut self, file: std::path::PathBuf, name: String) {
        if self.job.is_some() {
            return;
        }
        let tx = self.tx.clone();
        let paths = self.paths.clone();
        let config = self.config.clone();

        self.job = Some(Job {
            label: format!("Pack {name}"),
            phase: "Leyendo el pack".to_string(),
            total: 0,
            done: 0,
            started: std::time::Instant::now(),
        });
        self.error = None;

        std::thread::spawn(move || {
            let http = HttpClient::new();
            let progress = Progress::new(GuiSink::new(tx.clone()));
            let result = (|| -> Result<String, crate::Error> {
                let index = mrpack::read_index(&file)?;

                let slug_instancia = {
                    let mut store = InstanceStore::load(&paths);
                    let mut instance = Instance::new(
                        &name,
                        index.mc_version().as_deref().unwrap_or("release"),
                        index.loader_kind(),
                    );
                    instance.loader_version = index.loader_version();
                    instance.from_pack = Some(name.clone());
                    let slug_instancia = store.add(instance, &paths)?;
                    store.save(&paths)?;
                    slug_instancia
                };
                let game_dir = paths.instance_dir(&slug_instancia);
                std::fs::create_dir_all(&game_dir).map_err(|e| crate::Error::io(&game_dir, e))?;

                let request = PlayRequest {
                    kind: index.loader_kind(),
                    mc_version: index.mc_version().unwrap_or_else(|| "release".into()),
                    loader_version: index.loader_version(),
                    game_dir: game_dir.clone(),
                    username: config.username_or_default(),
                    account: resolve_account(&config, &paths),
                    memory_mb: config.clamped_ram(),
                    width: 854,
                    height: 480,
                    java: config.java_path.clone(),
                    extra_jvm_args: Vec::new(),
                    optimize_jvm: config.optimized_jvm,
                    filter: config.version_filter(),
                };
                let opts = InstallOptions::default();
                install::prepare(&http, &paths, &request, &opts, &progress)?;
                mrpack::install(&http, &paths, &file, &game_dir, opts.threads, &progress)?;
                Ok(slug_instancia)
            })();
            match result {
                Ok(slug) => tx.send(Message::PackInstalled(slug)),
                Err(err) => tx.send(Message::Failed(err.to_string())),
            }
        });
    }

    fn install_options(&self) -> InstallOptions {
        InstallOptions {
            threads: self.config.threads.clamp(1, 16),
            dry_run: false,
            skip_assets: false,
            mojang_runtime: self.config.use_mojang_runtime,
        }
    }

    pub(crate) fn start_create(&mut self) {
        if self.job.is_some() {
            return;
        }
        let name = self.form.name.trim().to_string();
        if name.is_empty() {
            self.error = Some("Ponle nombre a la instancia.".to_string());
            return;
        }
        if self.form.mc.is_empty() {
            self.error = Some("Elige una versión de Minecraft.".to_string());
            return;
        }
        let loader_version = match self.chosen_loader_version() {
            Ok(value) => value,
            Err(message) => {
                self.error = Some(message);
                return;
            }
        };

        let kind = self.form.loader;
        let with_sodium = self.form.with_sodium && kind == LoaderKind::Fabric;
        let mc = self.form.mc.clone();
        let mut instance = Instance::new(&name, &mc, kind);
        instance.loader_version = loader_version.clone();
        instance.ram_mb = self.form.ram_mb;
        instance.width = self.form.width;
        instance.height = self.form.height;
        instance.performance_profile = self.form.performance_profile;

        let slug = match self.store.add(instance, &self.paths) {
            Ok(slug) => slug,
            Err(err) => {
                self.error = Some(err.to_string());
                return;
            }
        };
        if let Err(err) = self.store.save(&self.paths) {
            self.error = Some(err.to_string());
            return;
        }

        self.selected = Some(slug.clone());
        self.screen = Screen::Home;
        self.status = format!("«{name}» creada");
        self.start_install(
            format!("Instalando {name}"),
            kind,
            mc,
            loader_version,
            slug,
            with_sodium,
        );
    }

    pub(crate) fn start_repair(&mut self, slug: &str) {
        let Some(instance) = self.store.find(slug).cloned() else {
            return;
        };
        self.start_install(
            format!("Reparando {}", instance.name),
            instance.loader,
            instance.mc_version.clone(),
            instance.loader_version.clone(),
            slug.to_string(),
            false,
        );
    }

    /// Resuelve el manifiesto (vanilla + cargador) y baja lo que falte.
    fn start_install(
        &mut self,
        label: String,
        kind: LoaderKind,
        mc: String,
        loader_version: Option<String>,
        instance_slug: String,
        with_sodium: bool,
    ) {
        if self.job.is_some() {
            return;
        }
        let paths = self.paths.clone();
        let filter = self.config.version_filter();
        let opts = self.install_options();
        let tx = self.tx.clone();

        self.job = Some(Job {
            label,
            phase: "Preparando".to_string(),
            total: 0,
            done: 0,
            started: std::time::Instant::now(),
        });
        self.error = None;

        std::thread::spawn(move || {
            let http = HttpClient::new();
            let progress = Progress::new(GuiSink::new(tx.clone()));
            let result = loaders::resolve(
                &http,
                &paths,
                &progress,
                filter,
                kind,
                &mc,
                loader_version.as_deref(),
                &opts,
            )
            .and_then(|(version_id, version)| {
                install::download(&http, &paths, &version, &version_id, &opts, &progress)?;

                // Sodium (Fabric): un mod más en mods/, con hash SHA-1.
                if with_sodium && kind == LoaderKind::Fabric {
                    if let Some(sodium) = crate::core::sodium::latest_for(&http, &mc)? {
                        let game_dir = paths.instance_dir(&instance_slug);
                        let jar = crate::core::sodium::install(
                            &http,
                            &sodium,
                            &game_dir,
                            &progress,
                        )?;
                        progress.message(format!(
                            "Sodium {}: {}",
                            sodium.version_number,
                            jar.file_name().unwrap_or_default().to_string_lossy()
                        ));
                    } else {
                        progress.message(format!(
                            "Sodium aún no soporta Minecraft {mc}: se omite"
                        ));
                    }
                }
                Ok(version_id)
            });
            match result {
                Ok(version_id) => {
                    logging::info(&format!("instalación completada: {version_id}"));
                    tx.send(Message::JobDone(format!("«{version_id}» listo")));
                }
                Err(err) => {
                    logging::error(&format!("instalación fallida: {err}"));
                    tx.send(Message::Failed(err.to_string()));
                }
            }
        });
    }

    pub(crate) fn start_play(&mut self, slug: &str) {
        if self.job.is_some() {
            return;
        }
        let Some(instance) = self.store.find(slug).cloned() else {
            self.error = Some("Esa instancia ya no existe.".to_string());
            return;
        };

        let paths = self.paths.clone();
        let game_dir = instance.game_dir(&paths);
        if let Err(err) = std::fs::create_dir_all(&game_dir) {
            self.error = Some(crate::Error::io(&game_dir, err).to_string());
            return;
        }

        let request = PlayRequest {
            kind: instance.loader,
            mc_version: instance.mc_version.clone(),
            loader_version: instance.loader_version.clone(),
            game_dir,
            username: self.config.username_or_default(),
            account: {
                let paths = &self.paths;
                let config = &self.config;
                resolve_account(config, paths)
            },
            memory_mb: instance.ram_clamped(),
            width: instance.width,
            height: instance.height,
            java: instance
                .java_path
                .clone()
                .or_else(|| self.config.java_path.clone()),
            // Flags extra del perfil de rendimiento (Equilibrado no añade nada).
            extra_jvm_args: instance.performance_profile.extra_jvm_args(),
            optimize_jvm: self.config.optimized_jvm,
            filter: self.config.version_filter(),
        };
        let opts = self.install_options();
        let tx = self.tx.clone();
        let label = format!("Lanzando {}", instance.name);

        self.job = Some(Job {
            label,
            phase: "Preparando".to_string(),
            total: 0,
            done: 0,
            started: std::time::Instant::now(),
        });
        self.error = None;

        std::thread::spawn(move || {
            let http = HttpClient::new();
            let progress = Progress::new(GuiSink::new(tx.clone()));

            let slug_inicial = request_slug(&request);
            // El log de la sesión de juego empieza ANTES de preparar: así un fallo
            // de preparación (red, Java, instaladores…) también queda registrado y
            // en logs/game/ no quedan ficheros vacíos ni «fantasma».
            let mut mirror = crash::GameLogMirror::new(&paths, &slug_inicial);
            let version_id = instance_version_id(&request);
            mirror.write_line(&format!(
                "── McLite {} · sesión de juego ──\ninstancia: {slug_inicial} · {version_id} · {} MB · {}×{}",
                LAUNCHER_VERSION,
                request.memory_mb,
                request.width,
                request.height
            ));

            let prepared = match install::prepare(&http, &paths, &request, &opts, &progress) {
                Ok(prepared) => prepared,
                Err(err) => {
                    mirror.write_line(&format!("error al preparar: {err}"));
                    logging::error(&format!("fallo al preparar el lanzamiento: {err}"));
                    // Sesión fallida: __CRASH, expediente y panel con el motivo
                    // delante (aunque el juego ni llegara a arrancar).
                    finish_session(
                        &paths,
                        &slug_inicial,
                        mirror,
                        false,
                        Some(err.to_string()),
                        1,
                        &tx,
                    );
                    return;
                }
            };

            tx.send(Message::Progress(ProgressEvent::Phase(
                "Lanzando el juego".to_string(),
            )));
            let command_line = prepared.plan.display_string();
            tx.send(Message::Log(format!("$ {command_line}")));
            mirror.write_line(&format!("$ {command_line}"));
            logging::info(&format!(
                "lanzando {} con {}",
                prepared.version_id,
                prepared.java.display()
            ));

            let (log_tx, log_rx) = channel::<String>();
            let mut child = match prepared.plan.spawn(Some(log_tx)) {
                Ok(child) => child,
                Err(err) => {
                    mirror.write_line(&format!("error al arrancar: {err}"));
                    logging::error(&format!("no pudo arrancar el juego: {err}"));
                    finish_session(
                        &paths,
                        &slug_inicial,
                        mirror,
                        false,
                        Some(err.to_string()),
                        1,
                        &tx,
                    );
                    return;
                }
            };

            // La sesión corre desde que el proceso arrancó hasta que termina.
            let session_start = std::time::Instant::now();
            tx.send(Message::Playing { slug: request_slug(&request) });

            // Las líneas del juego van a la UI **y** al espejo en
            // logs/game/<instancia>/<fecha>.log, que sobrevive al cierre.
            let game_dir = request.game_dir.clone();
            let slug = slug_inicial.clone();
            let mut tail: Vec<String> = Vec::new();
            for line in log_rx {
                mirror.write_line(&line);
                tail.push(line.clone());
                if tail.len() > 400 {
                    tail.remove(0);
                }
                tx.send(Message::Log(line));
            }

            let status = child.wait();
            let ok = status
                .as_ref()
                .map(std::process::ExitStatus::success)
                .unwrap_or(false);
            let result = crash::classify(status, &game_dir, &tail);
            mirror.write_line(&match &result.cause {
                Some(cause) => format!("── fin: {cause} ──"),
                None => format!("── fin: ok, código {} ──", result.code),
            });
            logging::info(&format!(
                "el juego terminó: ok={} código={}",
                result.ok, result.code
            ));

            // La sesión se cierra con su nombre final (…__OK.log / …__CRASH.log) en
            // logs/game/, y si falló se monta el expediente y el log de mods. Los
            // ficheros del gameDir (crash report, hs_err de la JVM, latest.log) los
            // recogió classify() con el proceso recién muerto.
            let stamp = mirror.stamp().to_string();
            let session_log = mirror.finish(ok);
            let artifacts =
                crash::organize(&paths, &slug_inicial, &stamp, &result, &session_log);

            tx.send(Message::Played { slug: slug.clone() });
            tx.send(Message::PlaySession {
                slug,
                secs: session_start.elapsed().as_secs(),
            });
            tx.send(Message::GameExit(crash::GameExit {
                session_log,
                crash_dir: artifacts.crash_dir,
                summary: artifacts.summary,
                mod_log: artifacts.mod_log,
                ..result
            }));
        });
    }

    pub(crate) fn detect_javas(&mut self) {
        if self.javas_loading {
            return;
        }
        self.javas_loading = true;
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let found = java::detect_all();
            tx.send(Message::Javas(found));
        });
    }

    // ── Pintado ──────────────────────────────────────────────────────────────

    fn status_bar(&mut self, ui: &mut egui::Ui) {
        // Copias para no pelear con los préstamos dentro del closure.
        let job = self
            .job
            .as_ref()
            .map(|job| (job.label.clone(), job.phase.clone(), job.done, job.total));
        let error = self.error.clone();
        let status = self.status.clone();
        let mut clear_error = false;

        egui::Frame::new()
            .fill(theme::SIDEBAR)
            .inner_margin(egui::Margin::same(6))
            .show(ui, |ui| {
                if let Some((label, phase, done, total)) = job {
                    if total > 0 {
                        // Misma barra de progreso propia que en Home, versión mini.
                        let eta = self
                            .job
                            .as_ref()
                            .and_then(|job| job.speed_and_eta())
                            .map(|(speed, eta)| format!("{:.0}/s · queda {eta}", speed));
                        crate::ui::widgets::progress(
                            ui,
                            &label,
                            &phase,
                            done,
                            total,
                            eta,
                        );
                    } else {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label(format!("{label} · {phase}…"));
                        });
                    }
                } else {
                    // Punto de estado: verde OK / rojo error, con el texto al lado.
                    ui.horizontal(|ui| {
                        let (color, text) = match &error {
                            Some(err) => (theme::DANGER, format!("Error: {err}")),
                            None => (theme::accent_soft(), status.clone()),
                        };
                        let (dot, _) = ui.allocate_exact_size(
                            egui::vec2(10.0, 10.0),
                            egui::Sense::hover(),
                        );
                        ui.painter().circle_filled(dot.center(), 4.0, color);
                        ui.label(theme::muted(text));

                        ui.with_layout(
                            egui::Layout::right_to_left(egui::Align::Center),
                            |ui| {
                                ui.label(theme::muted(format!("McLite {LAUNCHER_VERSION}")));
                                if error.is_some() && ui.small_button("×").clicked() {
                                    clear_error = true;
                                }
                            },
                        );
                    });
                }
            });

        if clear_error {
            self.error = None;
        }
    }
}

/// El slug de la instancia que se pidió lanzar (para marcar «última partida»).
/// Credenciales para lanzar: cuenta Microsoft si hay sesión guardada (y
/// Client ID), refrescándola si caducó; `None` = offline con el nick.
/// También persiste la sesión renovada. Llamar ANTES de armar el PlayRequest.
fn resolve_account(
    config: &LauncherConfig,
    paths: &Paths,
) -> Option<crate::core::install::AccountCredentials> {
    let client_id = config.msa_client_id.as_deref()?;
    let session = msa::load_session(paths)?;
    let http = HttpClient::new();
    let account = if session.fresh() {
        msa::MsaAccount {
            username: session.username.clone(),
            uuid: session.uuid.clone(),
            mc_token: session.mc_token.clone(),
            refresh_token: session.refresh_token,
            expires_at: session.expires_at,
        }
    } else {
        match msa::refresh(&http, client_id, &session.refresh_token) {
            Ok(account) => account,
            Err(err) => {
                logging::warn(&format!(
                    "no se pudo refrescar la sesión de Microsoft: {err}; se lanza offline"
                ));
                return None;
            }
        }
    };
    let stored = msa::StoredSession::from_account(&account);
    let _ = msa::save_session(paths, &stored);
    Some(crate::core::install::AccountCredentials {
        username: account.username,
        uuid: account.uuid,
        access_token: account.mc_token,
    })
}

/// Lee un log y devuelve solo lo que se va a pintar: como mucho 400 líneas (por
/// el principio o por el final) y un aviso de cuánto se omitió. Un `latest.log`
/// del juego puede ocupar megas y pintarlo entero congelaría la ventana.
fn read_report(path: &std::path::Path, tail: bool) -> String {
    const MAX_LINES: usize = 400;
    const MAX_BYTES: usize = 2 * 1024 * 1024;

    let Ok(raw) = std::fs::read(path) else {
        return String::new();
    };
    let slice = if raw.len() > MAX_BYTES {
        &raw[raw.len() - MAX_BYTES..]
    } else {
        &raw[..]
    };
    let text = String::from_utf8_lossy(slice);
    let lines: Vec<&str> = text.lines().collect();
    if lines.len() <= MAX_LINES {
        return text.into_owned();
    }

    let omitted = lines.len() - MAX_LINES;
    if tail {
        format!(
            "… ({omitted} líneas anteriores omitidas)\n\n{}",
            lines[omitted..].join("\n")
        )
    } else {
        format!(
            "{}\n\n… ({omitted} líneas más abajo)",
            lines[..MAX_LINES].join("\n")
        )
    }
}

/// Cierra una sesión que no llegó a jugar (fallo de preparación o de arranque),
/// con el mismo tratamiento que un crash: log final, expediente y panel abierto.
fn finish_session(
    paths: &Paths,
    slug: &str,
    mirror: crash::GameLogMirror,
    ok: bool,
    cause: Option<String>,
    code: i32,
    tx: &MsgTx,
) {
    let stamp = mirror.stamp().to_string();
    let session_log = mirror.finish(ok);
    let exit = crash::GameExit {
        ok,
        code,
        cause,
        session_log: session_log.clone(),
        crash_dir: None,
        summary: None,
        mod_log: None,
        crash_report: None,
        jvm_log: None,
        game_latest_log: None,
    };
    let artifacts = crash::organize(paths, slug, &stamp, &exit, &session_log);
    tx.send(Message::GameExit(crash::GameExit {
        crash_dir: artifacts.crash_dir,
        summary: artifacts.summary,
        mod_log: artifacts.mod_log,
        ..exit
    }));
}

/// Id de versión con el que se lanzó (`fabric-loader-0.19.5-1.21.4`), que es lo
/// que aparece en las cabeceras del log y en el juego.
fn instance_version_id(request: &PlayRequest) -> String {
    crate::loaders::version_id_for(
        request.kind,
        &request.mc_version,
        request.loader_version.as_deref(),
    )
}

fn request_slug(request: &PlayRequest) -> String {
    request
        .game_dir
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

impl eframe::App for McLiteApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.drain();

        // Splash de arranque: logo + puntos que laten; dura ~1,4 s.
        if self.splash {
            let elapsed = self.splash_start.elapsed();
            if elapsed.as_secs_f32() >= 1.4 {
                self.splash = false;
            } else {
                ctx.request_repaint_after(Duration::from_millis(33));
                egui::CentralPanel::default().show(ctx, |ui| {
                    ui.vertical_centered(|ui| {
                        ui.add_space((ui.available_height() * 0.30).max(24.0));
                        theme::grass_block(ui, 72.0);
                        ui.add_space(10.0);
                        ui.label(theme::title("McLite"));
                        ui.add_space(18.0);
                        ui.horizontal_centered(|ui| {
                            let t = elapsed.as_secs_f32();
                            for i in 0..3 {
                                let phase = (t * 2.2 + i as f32 * 0.33) % 1.0;
                                let alpha = (1.0 - phase).clamp(0.25, 1.0);
                                let (rect, _) =
                                    ui.allocate_exact_size(egui::vec2(12.0, 8.0), egui::Sense::hover());
                                ui.painter()
                                    .circle_filled(rect.center(), 3.0, theme::accent().gamma_multiply(alpha));
                            }
                        });
                    });
                });
                return;
            }
        }

        // Recordar la última instancia seleccionada (barato: solo al cambiar).
        if self.config.last_instance.as_deref() != self.selected.as_deref() {
            self.config.last_instance = self.selected.clone();
            let _ = self.config.save(&self.paths);
        }

        // Y el tamaño de la ventana (para restaurarlo al arrancar).
        let size = ctx.input(|input| input.screen_rect.size());
        if size.x > 100.0 && size.y > 100.0 {
            let changed = self
                .config
                .window
                .map(|window| {
                    (window.width - size.x).abs() > 4.0 || (window.height - size.y).abs() > 4.0
                })
                .unwrap_or(true);
            if changed {
                self.config.window = Some(crate::core::config::WindowSize {
                    width: size.x,
                    height: size.y,
                });
                let _ = self.config.save(&self.paths);
            }
        }

        // Transición de pantalla: se anima la entrada (caída leve que se asienta).
        let previous = self.screen_from.unwrap_or(self.screen);
        if self.screen != previous {
            self.screen_fade = 0.0;
        }
        self.screen_from = Some(self.screen);
        if self.screen_fade < 1.0 {
            let delta = ctx.input(|input| input.stable_dt).min(0.06);
            self.screen_fade = (self.screen_fade + delta / 0.18).min(1.0);
        }

        // Fondo de la ventana (wallpaper) detrás de todos los paneles: imagen
        // del usuario o captura reciente, con degradado oscuro encima.
        let bg_path = if self.config.wallpaper_enabled {
            let latest = if self.extras_for.as_deref() == self.selected.as_deref() {
                self.shots_cache.first().map(|shot| shot.path.clone())
            } else {
                None
            };
            crate::ui::background::resolve_path(self.config.wallpaper.as_ref(), latest.as_deref())
        } else {
            None
        };
        let bg_tex = bg_path.and_then(|path| {
            crate::ui::background::texture(ctx, &path, self.config.wallpaper_blur)
        });
        crate::ui::background::paint(ctx, bg_tex.as_ref());
        // Con imagen de fondo, los paneles se vuelven translúcidos (efecto
        // "glass"); sin ella, conservan su color sólido de siempre.
        let panel_fill = if bg_tex.is_some() {
            egui::Color32::from_black_alpha(150)
        } else {
            theme::SIDEBAR
        };

        // Barra superior: logo, pestañas y cuenta (siempre encima del fondo).
        crate::ui::topbar::show(self, ctx, bg_tex.is_some());

        // Barra de estado degradada, esquinas superiores redondeadas.
        egui::TopBottomPanel::bottom("status_bar")
            .frame(
                egui::Frame::new()
                    .fill(panel_fill)
                    .inner_margin(egui::Margin::same(6))
                    .corner_radius(egui::CornerRadius { nw: 8, ne: 8, sw: 0, se: 0 }),
            )
            .show(ctx, |ui| self.status_bar(ui));

        egui::SidePanel::left("instances")
            .frame(egui::Frame::new().fill(panel_fill))
            .default_width(244.0)
            .min_width(208.0)
            .max_width(320.0)
            .resizable(false)
            .show(ctx, |ui| instances::show(self, ui));

        let screen = self.screen;
        let fade = self.screen_fade;
        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(if bg_tex.is_some() {
                egui::Color32::from_black_alpha(170)
            } else {
                theme::BG
            }))
            .show(ctx, |ui| {
            // Entrada de pantalla: pequeño desplazamiento vertical que se asienta.
            let offset = (1.0 - fade) * 10.0;
            egui::Frame::new()
                .outer_margin(egui::Margin { top: (offset as i8), ..Default::default() })
                .show(ui, |ui| match screen {
                    Screen::Home => home::show(self, ui),
                    Screen::New => new_instance::show(self, ui),
                    Screen::Edit => edit_instance::show(self, ui),
                    Screen::Settings => settings::show(self, ui),
                });
            // Repintar hasta terminar la transición.
            if fade < 1.0 {
                ctx.request_repaint();
            }
        });

        // El panel de crash va encima de todo: es lo que el usuario tiene que ver.
        crate::ui::crash::show(self, ctx);
        self.show_toasts(ctx);

        self.handle_shortcuts(ctx);
        self.handle_dropped_files(ctx);

        // Repintado por evento: los hilos despiertan la GUI al enviar (MsgTx).
        // Solo mientras hay trabajo (ETA/velocidad cambian con el tiempo) o una
        // transición en curso se necesita un pulso periódico; en reposo, 0 % CPU.
        if self.job.is_some() || self.screen_fade < 1.0 || !self.toasts.is_empty() || self.msa_login.is_some() {
            ctx.request_repaint_after(Duration::from_millis(33));
        } else if self.playing.is_some() || self.crash_open {
            // Con el juego corriendo (ventana minimizada) o el panel de crash
            // abierto basta un latido por segundo: mientras juegas, el launcher
            // no debe consumir prácticamente nada.
            ctx.request_repaint_after(Duration::from_millis(1000));
        }
    }
}

impl McLiteApp {
    /// Atajos de teclado globales.
    fn handle_shortcuts(&mut self, ctx: &egui::Context) {
        // No mientras hay un trabajo en curso (evita lanzar dos veces, etc.).
        let busy = self.job.is_some();
        ctx.input(|input| {
            let ctrl = input.modifiers.ctrl;
            if !busy && ctrl && input.key_pressed(egui::Key::Enter) {
                if let Some(slug) = self.selected.clone() {
                    self.start_play(&slug);
                }
            }
            if !busy && ctrl && input.key_pressed(egui::Key::N) {
                self.open_new();
            }
            // Volver a Home con Esc (desde Edit/New), salvo si el panel de crash
            // está abierto: ahí Esc es para cerrarlo.
            if input.key_pressed(egui::Key::Escape)
                && self.screen != Screen::Home
                && !self.crash_open
            {
                self.screen = Screen::Home;
                self.confirm_delete = None;
            }
        });
        // Esc cierra primero el panel de crash (es lo que está encima).
        if ctx.input(|input| input.key_pressed(egui::Key::Escape)) && self.crash_open {
            self.crash_open = false;
        }
    }

    /// Drag & drop: un .mrpack inicia la instalación del pack; un .jar se copia
    /// a mods/ de la instancia seleccionada (solo Fabric).
    fn handle_dropped_files(&mut self, ctx: &egui::Context) {
        let dropped: Vec<std::path::PathBuf> = ctx.input(|input| input.raw.dropped_files.clone())
            .into_iter()
            .filter_map(|file| file.path)
            .collect();
        for path in dropped {
            let extension = path
                .extension()
                .map(|ext| ext.to_string_lossy().to_lowercase())
                .unwrap_or_default();
            match extension.as_str() {
                "mrpack" => self.install_local_mrpack(path),
                "jar" => self.install_local_jar(path),
                // Un .zip puede ser backup de McLite o pack de CurseForge: se
                // distingue por el manifiesto que lleve dentro.
                "zip" => {
                    if curseforge::is_curseforge_zip(&path) {
                        self.install_local_curseforge(path);
                    } else {
                        self.import_backup_from_file(path);
                    }
                }
                "png" => {
                    // En Ajustes, una imagen arrastrada se convierte en fondo;
                    // en el resto de pantallas, un .png sigue siendo una skin.
                    if self.screen == Screen::Settings {
                        self.set_wallpaper(path);
                    } else {
                        match crate::core::skins::from_local_png(&path) {
                            Ok(bytes) => self.apply_skin_bytes(bytes),
                            Err(err) => self.error = Some(err.to_string()),
                        }
                    }
                }
                "jpg" | "jpeg" | "webp" => {
                    if self.screen == Screen::Settings {
                        self.set_wallpaper(path);
                    } else {
                        self.notify(
                            "Para usar la imagen de fondo, arrástrala estando en Ajustes",
                            ToastKind::Error,
                        );
                    }
                }
                other => self.notify(
                    format!("No sé instalar .{other} (prueba .mrpack, .jar o .png de skin)"),
                    ToastKind::Error,
                ),
            }
        }
    }

    /// Usa una imagen arrastrada como fondo de la ventana.
    pub fn set_wallpaper(&mut self, path: std::path::PathBuf) {
        self.config.wallpaper = Some(path);
        self.config.wallpaper_enabled = true;
        let _ = self.config.save(&self.paths);
        self.notify("Fondo actualizado", ToastKind::Ok);
    }

    /// Instala un .mrpack arrastrado a la ventana (flujo del pack).
    fn install_local_mrpack(&mut self, path: std::path::PathBuf) {
        if self.job.is_some() {
            self.notify("Espera a que termine lo que está en curso", ToastKind::Error);
            return;
        }
        let name = path
            .file_stem()
            .map(|stem| stem.to_string_lossy().to_string())
            .unwrap_or_else(|| "Pack local".to_string());
        self.start_pack_install_from_file(path, name);
    }

    /// Instala un pack de CurseForge arrastrado a la ventana: igual que el flujo
    /// del .mrpack, pero los mods se resuelven con cfwidget (projectID/fileID).
    pub(crate) fn install_local_curseforge(&mut self, path: std::path::PathBuf) {
        if self.job.is_some() {
            self.notify("Espera a que termine lo que está en curso", ToastKind::Error);
            return;
        }
        let name = path
            .file_stem()
            .map(|stem| stem.to_string_lossy().to_string())
            .unwrap_or_else(|| "Pack de CurseForge".to_string());
        let tx = self.tx.clone();
        let paths = self.paths.clone();
        let config = self.config.clone();

        self.job = Some(Job {
            label: format!("Pack {name}"),
            phase: "Leyendo el pack".to_string(),
            total: 0,
            done: 0,
            started: std::time::Instant::now(),
        });
        self.error = None;

        std::thread::spawn(move || {
            let http = HttpClient::new();
            let progress = Progress::new(GuiSink::new(tx.clone()));
            let result = (|| -> Result<String, crate::Error> {
                let manifest = curseforge::read_manifest(&path)?;
                let (kind, loader_version) = match manifest.loader() {
                    Some(parts) => parts,
                    None => {
                        return Err(crate::Error::Unsupported(
                            "el pack pide un cargador que no conozco (¿quilt? ¿vanilla?)".into(),
                        ));
                    }
                };
                let mc_version = if manifest.minecraft.version.is_empty() {
                    "release".to_string()
                } else {
                    manifest.minecraft.version.clone()
                };

                let slug_instancia = {
                    let mut store = InstanceStore::load(&paths);
                    let mut instance = Instance::new(&name, &mc_version, kind);
                    instance.loader_version = Some(loader_version.clone());
                    instance.from_pack = Some(name.clone());
                    let slug_instancia = store.add(instance, &paths)?;
                    store.save(&paths)?;
                    slug_instancia
                };
                let game_dir = paths.instance_dir(&slug_instancia);
                std::fs::create_dir_all(&game_dir)
                    .map_err(|e| crate::Error::io(&game_dir, e))?;

                let request = PlayRequest {
                    kind,
                    mc_version: mc_version.clone(),
                    loader_version: Some(loader_version),
                    game_dir: game_dir.clone(),
                    username: config.username_or_default(),
                    account: resolve_account(&config, &paths),
                    memory_mb: config.clamped_ram(),
                    width: 854,
                    height: 480,
                    java: config.java_path.clone(),
                    extra_jvm_args: Vec::new(),
                    optimize_jvm: config.optimized_jvm,
                    filter: config.version_filter(),
                };
                let opts = InstallOptions::default();
                install::prepare(&http, &paths, &request, &opts, &progress)?;
                curseforge::install(&http, &paths, &path, &game_dir, opts.threads, &progress)?;
                Ok(slug_instancia)
            })();
            match result {
                Ok(slug) => tx.send(Message::PackInstalled(slug)),
                Err(err) => tx.send(Message::Failed(err.to_string())),
            }
        });
    }

    /// Aplica una skin (bytes PNG) a la instancia seleccionada: la deja donde
    /// CustomSkinLoader la lee y refresca la preview de Ajustes.
    pub(crate) fn apply_skin_bytes(&mut self, bytes: Vec<u8>) {
        let Some(slug) = self.selected.clone() else {
            self.notify(
                "Selecciona una instancia antes de aplicar la skin",
                ToastKind::Error,
            );
            return;
        };
        let Some(instance) = self.store.find(&slug) else {
            return;
        };
        if matches!(instance.loader, LoaderKind::Vanilla | LoaderKind::OptiFine) {
            self.notify(
                "Vanilla offline no soporta skins: usa Fabric/Forge con el soporte instalado",
                ToastKind::Error,
            );
            return;
        }
        let nick = self.config.username_or_default();
        let game_dir = instance.game_dir(&self.paths);
        match crate::core::skins::apply_to_instance(&bytes, &nick, &game_dir) {
            Ok(_) => {
                self.skin_fingerprint = crate::core::skins::fingerprint(&bytes);
                self.notify(
                    format!("Skin aplicada a «{}»", instance.name),
                    ToastKind::Ok,
                );
            }
            Err(err) => self.error = Some(err.to_string()),
        }
    }

    /// Baja la skin del nick premium (si existe) y la aplica.
    pub(crate) fn apply_premium_skin(&mut self) {
        let nick = self.config.username_or_default();
        let paths = self.paths.clone();
        let tx = self.tx.clone();
        self.job = Some(Job {
            label: "Skin".into(),
            phase: format!("Buscando la skin de {nick}"),
            total: 0,
            done: 0,
            started: std::time::Instant::now(),
        });
        std::thread::spawn(move || {
            let http = HttpClient::new();
            let result = crate::core::skins::resolve_for_nick(&http, &paths, &nick)
                .ok_or_else(|| {
                    crate::Error::Unsupported(format!(
                        "el nick «{nick}» no existe o no tiene skin premium"
                    ))
                });
            match result {
                Ok(bytes) => tx.send(Message::SkinResolved(bytes)),
                Err(err) => tx.send(Message::Failed(err.to_string())),
            }
        });
    }

    /// Copia un .jar a mods/ de la instancia seleccionada (solo Fabric).
    fn install_local_jar(&mut self, path: std::path::PathBuf) {
        let Some(slug) = self.selected.clone() else {
            self.notify("Selecciona una instancia antes de soltar mods", ToastKind::Error);
            return;
        };
        let Some(instance) = self.store.find(&slug) else {
            return;
        };
        if instance.loader != LoaderKind::Fabric {
            self.notify(
                "Los mods sueltos van en instancias Fabric",
                ToastKind::Error,
            );
            return;
        }
        let mods_dir = instance.game_dir(&self.paths).join("mods");
        if let Err(err) = std::fs::create_dir_all(&mods_dir) {
            self.error = Some(crate::Error::io(&mods_dir, err).to_string());
            return;
        }
        let file_name = path
            .file_name()
            .map(|name| name.to_os_string())
            .unwrap_or_default();
        let dest = mods_dir.join(file_name);
        match std::fs::copy(&path, &dest) {
            Ok(_) => {
                self.notify(
                    format!("Mod copiado a «{}»", instance.name),
                    ToastKind::Ok,
                );
                self.refresh_instance_extras();
            }
            Err(err) => {
                self.error = Some(crate::Error::io(&dest, err).to_string());
            }
        }
    }
}

/// Registra fallos de arranque en un log junto al exe: con subsistema "windows"
/// no hay consola, así que un pánico o un error de wgpu moriría en silencio.
pub(crate) fn report_fatal(message: &str) {
    crash_log(message);
    eprintln!("{message}");
}

fn crash_log(message: &str) {
    let path = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join("mclite-crash.log")))
        .unwrap_or_else(|| std::env::temp_dir().join("mclite-crash.log"));
    let seconds = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0);
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        use std::io::Write as _;
        let _ = writeln!(file, "[{seconds}] {message}");
    }
}

/// Los pánicos (p. ej. al crear la app o inicializar la GPU) quedan en el log.
fn install_panic_hook() {
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        crash_log(&format!("pánico: {info}"));
        default_hook(info);
    }));
}

/// Abre la ventana. Sin argumentos en la CLI, la GUI es la cara del launcher.
///
/// El backend de render se elige en `render::run`: wgpu si la GPU pasa la prueba
/// de texturas y, si no, OpenGL. `override_mode` viene de `--renderer`/`--gl`;
/// si es `None` mandan `MCLITE_RENDERER` y luego la config.
pub fn run(override_mode: Option<crate::render::Mode>) -> std::process::ExitCode {
    install_panic_hook();

    let paths = Paths::discover()
        .unwrap_or_else(|_| Paths::with_root(std::env::temp_dir().join("mclite")));
    // El log se abre ANTES de elegir backend: así queda registrado qué GPU hay y
    // qué intentos se hicieron, que es justo lo que hace falta para diagnosticar
    // un fallo de render en otra máquina.
    logging::init(&paths);

    let config = LauncherConfig::load(&paths);
    let mode = override_mode
        .or_else(crate::render::Mode::from_env)
        .or_else(|| config.renderer.as_deref().and_then(crate::render::Mode::parse))
        .unwrap_or_default();

    let saved_size = config.window.map(|window| [window.width, window.height]);

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title(format!("McLite {LAUNCHER_VERSION}"))
            .with_inner_size(saved_size.unwrap_or([980.0_f32, 620.0]))
            .with_min_inner_size([820.0_f32, 520.0])
            // La UI se adapta a cualquier pantalla: si la del usuario es pequeña
            // (o tiene la escala de Windows al 150 %), la ventana no debe nacer
            // más grande que el escritorio.
            .with_maximized(false),
        ..Default::default()
    };

    crate::render::run(mode, "McLite".to_string(), options)
}
