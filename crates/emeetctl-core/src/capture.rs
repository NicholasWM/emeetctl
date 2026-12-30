//! Captura da tela no X11: a tela inteira, um monitor, uma área de trabalho ou
//! uma janela, e várias dessas escolhas juntas, lado a lado num quadro só.
//!
//! O conteúdo de cada janela vem do pixmap dela (extensão Composite), não do que
//! aparece no monitor. Por isso uma janela coberta, ou numa área de trabalho que
//! não está à vista, é gravada do mesmo jeito. A área de trabalho fora de vista
//! é montada com as janelas dela, na ordem em que estão empilhadas; a que está à
//! vista é lida direto da tela, com a barra do sistema e os menus.
//!
//! Os quadros crus vão para o ffmpeg por um pipe ([`feed`]).

use crate::{Error, Result};
use serde::Serialize;
use std::io::Write;
use std::time::{Duration, Instant};
use x11rb::connection::{Connection, RequestConnection};
use x11rb::protocol::composite::ConnectionExt as _;
use x11rb::protocol::randr::ConnectionExt as _;
use x11rb::protocol::shm::{self, ConnectionExt as _};
use x11rb::protocol::xfixes::ConnectionExt as _;
use x11rb::protocol::xproto::{Atom, AtomEnum, ConnectionExt as _, ImageFormat, MapState, Window};
use x11rb::rust_connection::RustConnection;

/// O maior lado que o H.264 da GPU aceita; quadro maior sai reduzido.
pub const MAX_SIDE: u32 = 4096;
/// Fundo de uma área de trabalho fora de vista (o papel de parede é do GNOME).
const BACKDROP: u32 = 0x00_24_24_28;
const EVERY_DESKTOP: u32 = u32::MAX;

/// O que gravar.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase", tag = "kind")]
pub enum Target {
    /// Todos os monitores, como estão.
    Screen,
    /// Um monitor, pelo nome da saída (`DP-1`).
    Monitor { name: String },
    /// Uma área de trabalho (a primeira é 1), inteira ou só num monitor.
    Workspace {
        number: u32,
        monitor: Option<String>,
    },
    /// Uma janela, pelo id do X11.
    Window { id: u32 },
}

impl std::fmt::Display for Target {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Target::Screen => write!(f, "tela inteira"),
            Target::Monitor { name } => write!(f, "monitor {name}"),
            Target::Workspace {
                number,
                monitor: None,
            } => write!(f, "área {number}"),
            Target::Workspace {
                number,
                monitor: Some(m),
            } => write!(f, "área {number} em {m}"),
            Target::Window { id } => write!(f, "janela {id:#x}"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MonitorInfo {
    pub name: String,
    pub primary: bool,
    #[serde(flatten)]
    pub rect: Rect,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WorkspaceInfo {
    /// A primeira é 1.
    pub number: u32,
    pub name: String,
    /// É a que está à vista.
    pub current: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WindowInfo {
    pub id: u32,
    pub title: String,
    /// O programa (`google-chrome`).
    pub app: String,
    /// Área de trabalho; `None` = em todas.
    pub workspace: Option<u32>,
    pub minimized: bool,
}

/// Tudo o que dá para escolher agora.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Targets {
    pub monitors: Vec<MonitorInfo>,
    pub workspaces: Vec<WorkspaceInfo>,
    /// A usada por último vem primeiro.
    pub windows: Vec<WindowInfo>,
}

impl Targets {
    /// O nome de um alvo para gente ler.
    pub fn label(&self, t: &Target) -> String {
        match t {
            Target::Workspace { number, monitor } => {
                let name = self.workspaces.iter().find(|w| w.number == *number);
                let name = name.map_or(String::new(), |w| format!(" ({})", w.name));
                let at = monitor
                    .as_ref()
                    .map_or(String::new(), |m| format!(" em {m}"));
                format!("área {number}{name}{at}")
            }
            Target::Window { id } => match self.windows.iter().find(|w| w.id == *id) {
                Some(w) => format!("janela \"{}\"", w.title),
                None => t.to_string(),
            },
            _ => t.to_string(),
        }
    }

    /// Um monitor pelo nome da saída.
    pub fn monitor(&self, s: &str) -> Result<Target> {
        let m = self.find_monitor(s)?;
        Ok(Target::Monitor {
            name: m.name.clone(),
        })
    }

    fn find_monitor(&self, s: &str) -> Result<&MonitorInfo> {
        self.monitors
            .iter()
            .find(|m| m.name.eq_ignore_ascii_case(s.trim()))
            .ok_or_else(|| {
                let names: Vec<&str> = self.monitors.iter().map(|m| m.name.as_str()).collect();
                Error::Invalid(format!(
                    "monitor '{s}' não existe (há {})",
                    names.join(", ")
                ))
            })
    }

    /// Uma área de trabalho: `2`, `Trabalho`, `atual`, e `2@DP-1` para um monitor só.
    pub fn workspace(&self, s: &str) -> Result<Target> {
        let (area, monitor) = match s.rsplit_once('@') {
            Some((a, m)) => (a.trim(), Some(self.find_monitor(m)?.name.clone())),
            None => (s.trim(), None),
        };
        let wanted = area.to_lowercase();
        let found = self.workspaces.iter().find(|w| match wanted.as_str() {
            "atual" | "current" => w.current,
            _ => w.number.to_string() == wanted || w.name.to_lowercase() == wanted,
        });
        let Some(w) = found else {
            let names: Vec<String> = self
                .workspaces
                .iter()
                .map(|w| format!("{} {}", w.number, w.name))
                .collect();
            return Err(Error::Invalid(format!(
                "área de trabalho '{area}' não existe (há {})",
                names.join(", ")
            )));
        };
        Ok(Target::Workspace {
            number: w.number,
            monitor,
        })
    }

    /// Uma janela pelo id (`0x2800003`) ou por um trecho do título ou do programa.
    /// Trecho que serve em mais de uma é erro: gravar a janela errada é pior.
    pub fn window(&self, s: &str) -> Result<Target> {
        let s = s.trim();
        let id = match s.strip_prefix("0x") {
            Some(h) => u32::from_str_radix(h, 16).ok(),
            None => s.parse().ok(),
        };
        if let Some(w) = self.windows.iter().find(|w| Some(w.id) == id) {
            return Ok(Target::Window { id: w.id });
        }
        let wanted = s.to_lowercase();
        let found: Vec<&WindowInfo> = self
            .windows
            .iter()
            .filter(|w| {
                !wanted.is_empty()
                    && (w.title.to_lowercase().contains(&wanted)
                        || w.app.to_lowercase().contains(&wanted))
            })
            .collect();
        match found.as_slice() {
            [w] => Ok(Target::Window { id: w.id }),
            [] => Err(Error::Invalid(format!("nenhuma janela com '{s}'"))),
            many => {
                let list: Vec<String> = many
                    .iter()
                    .map(|w| format!("\n  {:#x}  {}", w.id, w.title))
                    .collect();
                Err(Error::Invalid(format!(
                    "'{s}' serve em {} janelas; use o id de uma:{}",
                    many.len(),
                    list.concat()
                )))
            }
        }
    }
}

/// Monitores, áreas de trabalho e janelas de agora.
pub fn targets() -> Result<Targets> {
    X::open()?.targets()
}

fn x11(e: impl std::fmt::Display) -> Error {
    Error::Invalid(format!("X11: {e}"))
}

x11rb::atom_manager! {
    Atoms: AtomsCookie {
        UTF8_STRING,
        _GTK_FRAME_EXTENTS,
        _NET_CLIENT_LIST_STACKING,
        _NET_CURRENT_DESKTOP,
        _NET_DESKTOP_NAMES,
        _NET_FRAME_EXTENTS,
        _NET_NUMBER_OF_DESKTOPS,
        _NET_WM_DESKTOP,
        _NET_WM_NAME,
        _NET_WM_STATE,
        _NET_WM_STATE_HIDDEN,
        _NET_WM_WINDOW_TYPE,
        _NET_WM_WINDOW_TYPE_DESKTOP,
        _NET_WM_WINDOW_TYPE_DOCK,
    }
}

/// Memória dividida com o servidor X, por onde os pixels chegam.
struct Shm {
    seg: shm::Seg,
    ptr: *mut u8,
    len: usize,
}

// O ponteiro só é usado por quem tem o `X`, uma thread por vez.
unsafe impl Send for Shm {}

struct X {
    conn: RustConnection,
    root: Window,
    atoms: Atoms,
    shm: Option<Shm>,
}

impl Drop for X {
    fn drop(&mut self) {
        self.drop_shm();
    }
}

/// Pixels de um pedaço da tela ou de uma janela, em BGRA.
struct Image<'a> {
    px: &'a [u32],
    width: u32,
    height: u32,
    /// Tem transparência (cantos e sombra).
    alpha: bool,
}

impl X {
    fn open() -> Result<X> {
        crate::record::screen()?;
        let (conn, n) = x11rb::connect(None).map_err(x11)?;
        let root = conn.setup().roots[n].root;
        for ext in ["Composite", "MIT-SHM", "XFIXES", "RANDR"] {
            if conn.extension_information(ext).map_err(x11)?.is_none() {
                return Err(x11(format!("falta a extensão {ext}")));
            }
        }
        // sem negociar a versão, o servidor recusa os pedidos novos
        conn.composite_query_version(0, 4).map_err(x11)?;
        conn.xfixes_query_version(5, 0).map_err(x11)?;
        conn.randr_query_version(1, 5).map_err(x11)?;
        let atoms = Atoms::new(&conn).map_err(x11)?.reply().map_err(x11)?;
        Ok(X {
            conn,
            root,
            atoms,
            shm: None,
        })
    }

    fn u32s(&self, w: Window, prop: Atom) -> Vec<u32> {
        self.conn
            .get_property(false, w, prop, AtomEnum::ANY, 0, 4096)
            .ok()
            .and_then(|c| c.reply().ok())
            .and_then(|r| r.value32().map(|v| v.collect()))
            .unwrap_or_default()
    }

    fn text(&self, w: Window, prop: Atom) -> String {
        self.conn
            .get_property(false, w, prop, AtomEnum::ANY, 0, 4096)
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|r| String::from_utf8_lossy(&r.value).into_owned())
            .unwrap_or_default()
    }

    fn current_desktop(&self) -> Option<u32> {
        self.u32s(self.root, self.atoms._NET_CURRENT_DESKTOP)
            .first()
            .copied()
    }

    fn desktop_of(&self, w: Window) -> Option<u32> {
        self.u32s(w, self.atoms._NET_WM_DESKTOP).first().copied()
    }

    fn minimized(&self, w: Window) -> bool {
        self.u32s(w, self.atoms._NET_WM_STATE)
            .contains(&self.atoms._NET_WM_STATE_HIDDEN)
    }

    /// Janelas de programas, de baixo para cima (sem o fundo e as barras).
    fn clients(&self) -> Vec<Window> {
        let a = &self.atoms;
        self.u32s(self.root, a._NET_CLIENT_LIST_STACKING)
            .into_iter()
            .filter(|w| {
                let t = self.u32s(*w, a._NET_WM_WINDOW_TYPE);
                !t.contains(&a._NET_WM_WINDOW_TYPE_DESKTOP)
                    && !t.contains(&a._NET_WM_WINDOW_TYPE_DOCK)
            })
            .collect()
    }

    fn monitors(&self) -> Result<Vec<MonitorInfo>> {
        let r = self
            .conn
            .randr_get_monitors(self.root, true)
            .map_err(x11)?
            .reply()
            .map_err(x11)?;
        r.monitors
            .iter()
            .map(|m| {
                let name = self.conn.get_atom_name(m.name).map_err(x11)?;
                Ok(MonitorInfo {
                    name: String::from_utf8_lossy(&name.reply().map_err(x11)?.name).into_owned(),
                    primary: m.primary,
                    rect: Rect {
                        x: m.x.into(),
                        y: m.y.into(),
                        width: m.width.into(),
                        height: m.height.into(),
                    },
                })
            })
            .collect()
    }

    fn targets(&self) -> Result<Targets> {
        let a = &self.atoms;
        let count = self.u32s(self.root, a._NET_NUMBER_OF_DESKTOPS);
        let names = self.text(self.root, a._NET_DESKTOP_NAMES);
        let mut names = names.split('\0');
        let current = self.current_desktop();
        let workspaces = (0..count.first().copied().unwrap_or(1))
            .map(|i| WorkspaceInfo {
                number: i + 1,
                name: match names.next() {
                    Some(n) if !n.is_empty() => n.into(),
                    _ => format!("Área {}", i + 1),
                },
                current: current == Some(i),
            })
            .collect();
        let windows = self
            .clients()
            .into_iter()
            .rev()
            .map(|w| {
                let mut title = self.text(w, a._NET_WM_NAME);
                if title.is_empty() {
                    title = self.text(w, AtomEnum::WM_NAME.into());
                }
                let class = self.text(w, AtomEnum::WM_CLASS.into());
                WindowInfo {
                    id: w,
                    title,
                    app: class.split('\0').next().unwrap_or("").into(),
                    workspace: self
                        .desktop_of(w)
                        .filter(|d| *d != EVERY_DESKTOP)
                        .map(|d| d + 1),
                    minimized: self.minimized(w),
                }
            })
            .collect();
        Ok(Targets {
            monitors: self.monitors()?,
            workspaces,
            windows,
        })
    }

    fn screen_rect(&self) -> Result<Rect> {
        // pergunta de novo: monitor ligado ou desligado muda o tamanho
        let g = self.conn.get_geometry(self.root).map_err(x11)?;
        let g = g.reply().map_err(x11)?;
        Ok(Rect {
            x: 0,
            y: 0,
            width: g.width.into(),
            height: g.height.into(),
        })
    }

    fn monitor_rect(&self, name: &str) -> Result<Rect> {
        self.monitors()?
            .into_iter()
            .find(|m| m.name == name)
            .map(|m| m.rect)
            .ok_or_else(|| Error::Invalid(format!("monitor {name} desligado")))
    }

    /// A moldura: a janela de cima, filha direta da raiz, que o gerenciador
    /// pode ter posto em volta da do programa.
    fn frame(&self, w: Window) -> Result<Window> {
        let mut w = w;
        loop {
            let t = self.conn.query_tree(w).map_err(x11)?.reply().map_err(x11)?;
            if t.parent == self.root || t.parent == x11rb::NONE {
                return Ok(w);
            }
            w = t.parent;
        }
    }

    /// Onde a janela está na tela, com a sombra e as bordas invisíveis.
    fn outer(&self, frame: Window) -> Result<Rect> {
        let g = self.conn.get_geometry(frame).map_err(x11)?;
        let g = g.reply().map_err(x11)?;
        let b = u32::from(g.border_width) * 2;
        Ok(Rect {
            x: g.x.into(),
            y: g.y.into(),
            width: u32::from(g.width) + b,
            height: u32::from(g.height) + b,
        })
    }

    /// A parte visível da janela, sem a sombra e as bordas invisíveis.
    fn visible(&self, client: Window, frame: Window, outer: Rect) -> Rect {
        if client != frame {
            // moldura do GNOME: a janela do programa mais a barra de título
            return self.framed(client).unwrap_or(outer);
        }
        // o programa desenha a própria moldura e diz quanto dela é sombra
        let e = self.u32s(client, self.atoms._GTK_FRAME_EXTENTS);
        let [l, r, t, b] = e[..] else { return outer };
        if l + r >= outer.width || t + b >= outer.height {
            return outer;
        }
        Rect {
            x: outer.x + l as i32,
            y: outer.y + t as i32,
            width: outer.width - l - r,
            height: outer.height - t - b,
        }
    }

    fn framed(&self, client: Window) -> Option<Rect> {
        let e = self.u32s(client, self.atoms._NET_FRAME_EXTENTS);
        let [l, r, t, b] = e[..] else { return None };
        let g = self.conn.get_geometry(client).ok()?.reply().ok()?;
        let at = self.conn.translate_coordinates(client, self.root, 0, 0);
        let at = at.ok()?.reply().ok()?;
        Some(Rect {
            x: i32::from(at.dst_x) - l as i32,
            y: i32::from(at.dst_y) - t as i32,
            width: u32::from(g.width) + l + r,
            height: u32::from(g.height) + t + b,
        })
    }

    fn drop_shm(&mut self) {
        if let Some(s) = self.shm.take() {
            let _ = self.conn.shm_detach(s.seg);
            let _ = self.conn.flush();
            unsafe { libc::shmdt(s.ptr.cast()) };
        }
    }

    fn reserve(&mut self, len: usize) -> Result<shm::Seg> {
        if let Some(s) = self.shm.as_ref().filter(|s| s.len >= len) {
            return Ok(s.seg);
        }
        self.drop_shm();
        let id = unsafe { libc::shmget(libc::IPC_PRIVATE, len, libc::IPC_CREAT | 0o600) };
        if id < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        let ptr = unsafe { libc::shmat(id, std::ptr::null(), 0) };
        let attached = if ptr as isize == -1 {
            Err(std::io::Error::last_os_error().into())
        } else {
            self.conn.generate_id().map_err(x11).and_then(|seg| {
                let c = self.conn.shm_attach(seg, id as u32, false).map_err(x11)?;
                c.check().map_err(x11)?;
                Ok(seg)
            })
        };
        // marcada para sumir: some quando os dois lados soltarem
        unsafe { libc::shmctl(id, libc::IPC_RMID, std::ptr::null_mut()) };
        match attached {
            Ok(seg) => {
                self.shm = Some(Shm {
                    seg,
                    ptr: ptr.cast(),
                    len,
                });
                Ok(seg)
            }
            Err(e) => {
                if ptr as isize != -1 {
                    unsafe { libc::shmdt(ptr) };
                }
                Err(e)
            }
        }
    }

    /// Lê `r` (relativo ao desenho) de uma janela ou de um pixmap.
    fn read(&mut self, drawable: u32, r: Rect) -> Result<Image<'_>> {
        let len = r.width as usize * r.height as usize;
        let seg = self.reserve(len * 4)?;
        let reply = self
            .conn
            .shm_get_image(
                drawable,
                r.x as i16,
                r.y as i16,
                r.width as u16,
                r.height as u16,
                !0,
                ImageFormat::Z_PIXMAP.into(),
                seg,
                0,
            )
            .map_err(x11)?
            .reply()
            .map_err(x11)?;
        if !matches!(reply.depth, 24 | 32) {
            return Err(x11(format!("profundidade {} sem suporte", reply.depth)));
        }
        let ptr = self.shm.as_ref().map(|s| s.ptr).ok_or(x11("sem memória"))?;
        Ok(Image {
            // o servidor já respondeu: acabou de escrever, e o shmat devolve
            // um endereço alinhado na página
            px: unsafe { std::slice::from_raw_parts(ptr.cast::<u32>(), len) },
            width: r.width,
            height: r.height,
            alpha: reply.depth == 32,
        })
    }

    /// Desenha a janela inteira no quadro, com `origin` da tela no canto dele.
    fn draw_window(&mut self, frame: Window, outer: Rect, c: &mut Canvas, origin: (i32, i32)) {
        let at = (outer.x - origin.0, outer.y - origin.1);
        let Ok(pixmap) = self.conn.generate_id() else {
            return;
        };
        let named = self
            .conn
            .composite_name_window_pixmap(frame, pixmap)
            .ok()
            .is_some_and(|k| k.check().is_ok());
        let whole = Rect {
            x: 0,
            y: 0,
            ..outer
        };
        if named {
            if let Ok(img) = self.read(pixmap, whole) {
                c.draw(&img, at);
            }
            let _ = self.conn.free_pixmap(pixmap);
            return;
        }
        // Janela em tela cheia: o GNOME a tira da composição, e ela está
        // direto na tela, à vista.
        let Ok(screen) = self.screen_rect() else {
            return;
        };
        if let Some(r) = intersect(outer, screen) {
            if let Ok(mut img) = self.read(self.root, r) {
                img.alpha = false;
                c.draw(&img, (r.x - origin.0, r.y - origin.1));
            }
        }
    }

    fn draw_screen(&mut self, r: Rect, c: &mut Canvas) -> Result<()> {
        let screen = self.screen_rect()?;
        if let Some(part) = intersect(r, screen) {
            let mut img = self.read(self.root, part)?;
            img.alpha = false;
            c.draw(&img, (part.x - r.x, part.y - r.y));
        }
        self.draw_cursor(c, (r.x, r.y));
        Ok(())
    }

    fn draw_cursor(&self, c: &mut Canvas, origin: (i32, i32)) {
        let Some(k) = self
            .conn
            .xfixes_get_cursor_image()
            .ok()
            .and_then(|c| c.reply().ok())
        else {
            return;
        };
        let img = Image {
            px: &k.cursor_image,
            width: k.width.into(),
            height: k.height.into(),
            alpha: true,
        };
        c.draw(
            &img,
            (
                i32::from(k.x) - i32::from(k.xhot) - origin.0,
                i32::from(k.y) - i32::from(k.yhot) - origin.1,
            ),
        );
    }

    /// Menus, listas e diálogos da janela, de baixo para cima.
    fn popups(&self, client: Window) -> Vec<Window> {
        let Ok(Ok(tree)) = self.conn.query_tree(self.root).map(|c| c.reply()) else {
            return vec![];
        };
        // janelas do mesmo programa têm o mesmo começo de id
        let own = self.conn.setup().resource_id_mask;
        let dialogs: Vec<Window> = self
            .clients()
            .into_iter()
            .filter(|w| *w != client && self.transient_for(*w) == Some(client))
            .filter_map(|w| self.frame(w).ok())
            .collect();
        tree.children
            .into_iter()
            .filter(|w| {
                if dialogs.contains(w) {
                    return true;
                }
                if (w ^ client) & !own != 0 {
                    return false;
                }
                let Ok(Ok(a)) = self.conn.get_window_attributes(*w).map(|c| c.reply()) else {
                    return false;
                };
                a.override_redirect
                    && a.map_state == MapState::VIEWABLE
                    && self.transient_for(*w).is_none_or(|t| t == client)
            })
            .collect()
    }

    fn transient_for(&self, w: Window) -> Option<Window> {
        self.u32s(w, AtomEnum::WM_TRANSIENT_FOR.into())
            .first()
            .copied()
    }

    /// O tamanho de um alvo agora.
    fn size(&self, t: &Target) -> Result<(u32, u32)> {
        let r = match t {
            Target::Screen | Target::Workspace { monitor: None, .. } => self.screen_rect()?,
            Target::Monitor { name }
            | Target::Workspace {
                monitor: Some(name),
                ..
            } => self.monitor_rect(name)?,
            Target::Window { id } => {
                let gone = |_| Error::Invalid(format!("a janela {id:#x} não existe mais"));
                let f = self.frame(*id).map_err(gone)?;
                self.visible(*id, f, self.outer(f).map_err(gone)?)
            }
        };
        Ok((r.width, r.height))
    }

    /// Desenha o alvo num quadro do tamanho dele.
    fn draw(&mut self, t: &Target) -> Result<Canvas> {
        match t {
            Target::Screen | Target::Monitor { .. } => {
                let r = match t {
                    Target::Monitor { name } => self.monitor_rect(name)?,
                    _ => self.screen_rect()?,
                };
                let mut c = Canvas::new(r.width, r.height, 0);
                self.draw_screen(r, &mut c)?;
                Ok(c)
            }
            Target::Workspace { number, monitor } => {
                let r = match monitor {
                    Some(m) => self.monitor_rect(m)?,
                    None => self.screen_rect()?,
                };
                let mut c = Canvas::new(r.width, r.height, BACKDROP);
                let desktop = number.saturating_sub(1);
                if self.current_desktop() == Some(desktop) {
                    self.draw_screen(r, &mut c)?;
                    return Ok(c);
                }
                for w in self.clients() {
                    let here = self
                        .desktop_of(w)
                        .is_some_and(|d| d == desktop || d == EVERY_DESKTOP);
                    if !here || self.minimized(w) {
                        continue;
                    }
                    // fechada no meio do quadro: fica de fora
                    let Ok(f) = self.frame(w) else { continue };
                    let Ok(outer) = self.outer(f) else { continue };
                    self.draw_window(f, outer, &mut c, (r.x, r.y));
                }
                Ok(c)
            }
            Target::Window { id } => {
                let f = self.frame(*id)?;
                let outer = self.outer(f)?;
                let r = self.visible(*id, f, outer);
                let mut c = Canvas::new(r.width, r.height, 0);
                self.draw_window(f, outer, &mut c, (r.x, r.y));
                let current = self.current_desktop();
                let in_view = self
                    .desktop_of(*id)
                    .is_some_and(|d| d == EVERY_DESKTOP || Some(d) == current);
                if in_view {
                    let popups = self.popups(*id);
                    for p in &popups {
                        if let Ok(o) = self.outer(*p) {
                            self.draw_window(*p, o, &mut c, (r.x, r.y));
                        }
                    }
                    // o ponteiro só entra quando está sobre ela
                    let under = self.conn.query_pointer(self.root).ok();
                    let under = under.and_then(|c| c.reply().ok()).map(|p| p.child);
                    if under.is_some_and(|w| w == f || popups.contains(&w)) {
                        self.draw_cursor(&mut c, (r.x, r.y));
                    }
                }
                Ok(c)
            }
        }
    }
}

fn intersect(a: Rect, b: Rect) -> Option<Rect> {
    let (x, y) = (a.x.max(b.x), a.y.max(b.y));
    let right = (a.x + a.width as i32).min(b.x + b.width as i32);
    let bottom = (a.y + a.height as i32).min(b.y + b.height as i32);
    (right > x && bottom > y).then(|| Rect {
        x,
        y,
        width: (right - x) as u32,
        height: (bottom - y) as u32,
    })
}

/// Um quadro em BGRx.
#[derive(Debug, Clone)]
pub struct Canvas {
    pub width: u32,
    pub height: u32,
    pub px: Vec<u32>,
}

impl Canvas {
    fn new(width: u32, height: u32, color: u32) -> Canvas {
        Canvas {
            width,
            height,
            px: vec![color; width as usize * height as usize],
        }
    }

    /// Põe a imagem no quadro, cortando o que passa das bordas.
    fn draw(&mut self, img: &Image, at: (i32, i32)) {
        let place = Rect {
            x: at.0,
            y: at.1,
            width: img.width,
            height: img.height,
        };
        let all = Rect {
            x: 0,
            y: 0,
            width: self.width,
            height: self.height,
        };
        let Some(r) = intersect(place, all) else {
            return;
        };
        let w = r.width as usize;
        for y in 0..r.height as usize {
            let to = (r.y as usize + y) * self.width as usize + r.x as usize;
            let from = ((r.y - at.1) as usize + y) * img.width as usize + (r.x - at.0) as usize;
            let (dst, src) = (&mut self.px[to..to + w], &img.px[from..from + w]);
            if !img.alpha {
                dst.copy_from_slice(src);
                continue;
            }
            for (d, s) in dst.iter_mut().zip(src) {
                *d = over(*s, *d);
            }
        }
    }

    /// Copia `c` para a caixa `r`: do tamanho dela ou menor, no centro; maior,
    /// reduzido para caber, sem esticar.
    fn place(&mut self, c: &Canvas, r: Rect) {
        let fit = (f64::from(r.width) / f64::from(c.width))
            .min(f64::from(r.height) / f64::from(c.height));
        let small;
        let c = if fit < 1.0 {
            small = c.shrink(
                ((f64::from(c.width) * fit) as u32).max(1),
                ((f64::from(c.height) * fit) as u32).max(1),
            );
            &small
        } else {
            c
        };
        let img = Image {
            px: &c.px,
            width: c.width,
            height: c.height,
            alpha: false,
        };
        let at = (
            r.x + (r.width - c.width) as i32 / 2,
            r.y + (r.height - c.height) as i32 / 2,
        );
        self.draw(&img, at);
    }

    /// Reduz pela média dos pixels de cada bloco, para o texto seguir legível.
    pub fn shrink(&self, width: u32, height: u32) -> Canvas {
        let (sw, sh) = (self.width as usize, self.height as usize);
        let (dw, dh) = (width as usize, height as usize);
        let mut out = Canvas::new(width, height, 0);
        for y in 0..dh {
            let y0 = y * sh / dh;
            let y1 = ((y + 1) * sh / dh).max(y0 + 1);
            for x in 0..dw {
                let x0 = x * sw / dw;
                let x1 = ((x + 1) * sw / dw).max(x0 + 1);
                let mut sum = [0u32; 3];
                for row in y0..y1 {
                    for p in &self.px[row * sw + x0..row * sw + x1] {
                        sum[0] += p & 0xff;
                        sum[1] += p >> 8 & 0xff;
                        sum[2] += p >> 16 & 0xff;
                    }
                }
                let n = ((y1 - y0) * (x1 - x0)) as u32;
                out.px[y * dw + x] = (sum[0] / n) | ((sum[1] / n) << 8) | ((sum[2] / n) << 16);
            }
        }
        out
    }

    fn bytes(&self) -> &[u8] {
        // u32 sem preenchimento: os mesmos bytes, na ordem B G R x
        unsafe { std::slice::from_raw_parts(self.px.as_ptr().cast(), self.px.len() * 4) }
    }
}

/// `src` (alfa já multiplicado) por cima de `dst`.
fn over(src: u32, dst: u32) -> u32 {
    match src >> 24 {
        255 => src,
        0 => dst,
        a => {
            let k = 255 - a;
            let mix = |shift: u32| {
                let d = (dst >> shift & 0xff) * k / 255;
                ((src >> shift & 0xff) + d).min(255) << shift
            };
            mix(0) | mix(8) | mix(16)
        }
    }
}

/// Onde cada escolha fica no quadro: uma grade, com células do tamanho da maior.
fn layout(sizes: &[(u32, u32)]) -> (u32, u32, Vec<Rect>) {
    let n = sizes.len() as u32;
    let columns = (1..=n).find(|c| c * c >= n).unwrap_or(1);
    let even = |v: u32| v + v % 2;
    let w = even(sizes.iter().map(|s| s.0).max().unwrap_or(2));
    let h = even(sizes.iter().map(|s| s.1).max().unwrap_or(2));
    let cells = (0..n)
        .map(|i| Rect {
            x: (i % columns * w) as i32,
            y: (i / columns * h) as i32,
            width: w,
            height: h,
        })
        .collect();
    (columns * w, n.div_ceil(columns) * h, cells)
}

/// Junta os alvos num quadro de tamanho fixo, o do começo da gravação.
pub struct Grabber {
    x: X,
    targets: Vec<(Target, Rect)>,
    canvas: Canvas,
}

impl Grabber {
    pub fn new(targets: &[Target]) -> Result<Grabber> {
        if targets.is_empty() {
            return Err(Error::Invalid("nada escolhido para gravar".into()));
        }
        let x = X::open()?;
        let sizes = targets
            .iter()
            .map(|t| x.size(t))
            .collect::<Result<Vec<_>>>()?;
        let (w, h, cells) = layout(&sizes);
        Ok(Grabber {
            x,
            targets: targets.iter().cloned().zip(cells).collect(),
            canvas: Canvas::new(w, h, 0),
        })
    }

    pub fn size(&self) -> (u32, u32) {
        (self.canvas.width, self.canvas.height)
    }

    /// O quadro de agora. Alvo que sumiu (janela fechada, monitor desligado)
    /// fica com a última imagem: a gravação e o som seguem.
    pub fn frame(&mut self) -> &Canvas {
        for (t, cell) in &self.targets {
            let Ok(c) = self.x.draw(t) else { continue };
            // a janela pode ter diminuído: apaga o que sobrou da imagem anterior
            if (c.width, c.height) != (cell.width, cell.height) {
                let black = Canvas::new(cell.width, cell.height, 0);
                self.canvas.place(&black, *cell);
            }
            self.canvas.place(&c, *cell);
        }
        &self.canvas
    }
}

/// Manda quadros para `out` no ritmo de `fps` até o outro lado fechar.
pub(crate) fn feed(mut g: Grabber, fps: u32, mut out: impl Write) {
    let step = Duration::from_secs(1) / fps.max(1);
    let mut next = Instant::now();
    while out.write_all(g.frame().bytes()).is_ok() {
        next += step;
        let now = Instant::now();
        match next.checked_duration_since(now) {
            Some(d) => std::thread::sleep(d),
            // atrasou: segue do agora, sem correr atrás dos quadros perdidos
            None => next = now,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Targets {
        let monitor = |name: &str, y| MonitorInfo {
            name: name.into(),
            primary: y > 0,
            rect: Rect {
                x: 0,
                y,
                width: 2560,
                height: 1080,
            },
        };
        let window = |id, title: &str, app: &str| WindowInfo {
            id,
            title: title.into(),
            app: app.into(),
            workspace: Some(1),
            minimized: false,
        };
        Targets {
            monitors: vec![monitor("HDMI-2", 1080), monitor("DP-1", 0)],
            workspaces: ["Trabalho", "Jogos"]
                .iter()
                .enumerate()
                .map(|(i, n)| WorkspaceInfo {
                    number: i as u32 + 1,
                    name: n.to_string(),
                    current: i == 1,
                })
                .collect(),
            windows: vec![
                window(0x2800003, "Agenda - Google Chrome", "google-chrome"),
                window(0x2800482, "Mail - Google Chrome", "google-chrome"),
                window(0x3400001, "Terminal", "gnome-terminal-server"),
            ],
        }
    }

    #[test]
    fn workspaces_by_number_name_and_monitor() {
        let t = sample();
        let area = |number, m: Option<&str>| Target::Workspace {
            number,
            monitor: m.map(String::from),
        };
        assert_eq!(t.workspace("1").unwrap(), area(1, None));
        assert_eq!(t.workspace("jogos").unwrap(), area(2, None));
        assert_eq!(t.workspace("atual").unwrap(), area(2, None));
        assert_eq!(t.workspace("1@dp-1").unwrap(), area(1, Some("DP-1")));
        assert!(t.workspace("9").is_err());
        assert!(t.workspace("1@VGA").is_err());
        assert_eq!(t.label(&area(1, Some("DP-1"))), "área 1 (Trabalho) em DP-1");
    }

    #[test]
    fn windows_by_id_or_a_piece_that_fits_only_one() {
        let t = sample();
        let agenda = Target::Window { id: 0x2800003 };
        assert_eq!(t.window("0x2800003").unwrap(), agenda);
        assert_eq!(t.window("agenda").unwrap(), agenda);
        assert_eq!(
            t.window("terminal").unwrap(),
            Target::Window { id: 0x3400001 }
        );
        let e = t.window("chrome").unwrap_err().to_string();
        assert!(e.contains("2 janelas") && e.contains("0x2800482"), "{e}");
        assert!(t.window("").is_err());
        assert!(t.window("firefox").is_err());
    }

    #[test]
    fn grid_keeps_even_sides_and_one_cell_per_target() {
        let (w, h, cells) = layout(&[(801, 601)]);
        assert_eq!((w, h, cells.len()), (802, 602, 1));
        let (w, h, cells) = layout(&[(2560, 1080), (800, 600)]);
        assert_eq!((w, h), (5120, 1080));
        assert_eq!((cells[1].x, cells[1].y), (2560, 0));
        let (w, h, cells) = layout(&[(100, 100); 3]);
        assert_eq!((w, h), (200, 200));
        assert_eq!((cells[2].x, cells[2].y), (0, 100));
    }

    #[test]
    fn drawing_clips_and_blends() {
        let mut c = Canvas::new(3, 2, 0x10_10_10);
        let px = [0xff_00_00_ff, 0, 0x80_80_00_00, 0xff_00_ff_00];
        let img = Image {
            px: &px,
            width: 2,
            height: 2,
            alpha: true,
        };
        // a coluna da esquerda da imagem cai fora
        c.draw(&img, (-1, 0));
        assert_eq!(c.px[0], 0x10_10_10);
        assert_eq!(c.px[3], 0xff_00_ff_00);
        c.draw(&img, (2, 0));
        assert_eq!(c.px[2], 0xff_00_00_ff);
        assert_eq!(c.px[5], 0x87_07_07);
        c.draw(&img, (50, 50));
    }

    #[test]
    fn bigger_windows_shrink_to_the_cell_and_smaller_ones_stay_centered() {
        let cell = Rect {
            x: 0,
            y: 0,
            width: 4,
            height: 4,
        };
        let mut c = Canvas::new(4, 4, 0);
        c.place(&Canvas::new(8, 8, 0x40_40_40), cell);
        assert!(c.px.iter().all(|p| *p == 0x40_40_40));
        let mut c = Canvas::new(4, 4, 0);
        c.place(&Canvas::new(2, 2, 0xff), cell);
        assert_eq!(c.px.iter().filter(|p| **p == 0xff).count(), 4);
        assert_eq!(c.px[5], 0xff);
    }
}
