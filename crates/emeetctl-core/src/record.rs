//! Gravação de vídeo (câmera + microfone) ou só de áudio, num arquivo.
//!
//! Quem grava é o `ffmpeg`, num processo filho: codificar H.264/VP9/Opus aqui
//! dentro seria reescrever o que ele já faz bem. O emeetctl escolhe as fontes e
//! os parâmetros e para a gravação do jeito certo (`q` na entrada padrão), para
//! o MP4 sair fechado e tocável.
//!
//! - Vídeo: com a câmera virtual ligada, lê de uma saída livre dela (YUYV), e a
//!   câmera continua disponível para o Meet e para a prévia. Sem ela, abre a
//!   S600L direto em MJPEG 1280×720 a 30 fps, o formato em que o zoom funciona.
//! - Áudio: qualquer entrada do PipeWire pelo nome do nó, via pipewire-pulse
//!   (a padrão do sistema, um microfone USB ou a entrada limpa).
//! - Gravação do PC ([`PcOptions`]): o som que sai do computador (monitor da
//!   saída padrão) e o microfone, cada um na sua trilha, e a tela (X11) se
//!   pedir vídeo: inteira, ou só os monitores, as áreas de trabalho e as
//!   janelas escolhidas ([`crate::capture`]). Trilhas separadas deixam a transcrição dizer quem
//!   falou ([`crate::transcribe`]).

use crate::capture::{self, Grabber, Target};
use crate::mic::{self, clean, PipeWire};
use crate::virtualcam;
use crate::{Error, Result};
use serde::Serialize;
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Format {
    Mp4,
    Mkv,
    Webm,
    Wav,
    Flac,
    Mp3,
    Opus,
    M4a,
    /// Matroska só de áudio: várias trilhas Opus (gravação do PC).
    Mka,
}

impl Format {
    pub const VIDEO: [Format; 3] = [Format::Mp4, Format::Mkv, Format::Webm];
    pub const AUDIO: [Format; 5] = [
        Format::Wav,
        Format::Flac,
        Format::Mp3,
        Format::Opus,
        Format::M4a,
    ];

    pub fn ext(self) -> &'static str {
        match self {
            Format::Mp4 => "mp4",
            Format::Mkv => "mkv",
            Format::Webm => "webm",
            Format::Wav => "wav",
            Format::Flac => "flac",
            Format::Mp3 => "mp3",
            Format::Opus => "opus",
            Format::M4a => "m4a",
            Format::Mka => "mka",
        }
    }

    pub fn has_video(self) -> bool {
        Format::VIDEO.contains(&self)
    }

    /// Nome curto para a interface.
    pub fn name(self) -> &'static str {
        match self {
            Format::Mp4 => "MP4",
            Format::Mkv => "MKV",
            Format::Webm => "WebM",
            Format::Wav => "WAV",
            Format::Flac => "FLAC",
            Format::Mp3 => "MP3",
            Format::Opus => "Opus",
            Format::M4a => "M4A",
            Format::Mka => "MKA",
        }
    }

    /// O que vai dentro do arquivo e quando escolher.
    pub fn hint(self) -> &'static str {
        match self {
            Format::Mp4 => "H.264 + AAC: abre em qualquer lugar (celular, WhatsApp, editores)",
            Format::Mkv => "H.264 + Opus: aguenta queda de energia no meio da gravação",
            Format::Webm => "VP9 + Opus: formato aberto da web, arquivo menor, usa mais CPU",
            Format::Wav => "PCM sem compressão: qualidade máxima, arquivo grande",
            Format::Flac => "sem perda, cerca de metade do WAV",
            Format::Mp3 => "compatível com tudo, ~190 kb/s",
            Format::Opus => "o melhor para voz, arquivo pequeno (128 kb/s)",
            Format::M4a => "AAC: o padrão de áudio do iPhone e do Mac",
            Format::Mka => {
                "Opus: tudo junto na trilha que o player toca, e cada fonte na sua trilha"
            }
        }
    }

    /// Parâmetros de codificação do ffmpeg.
    fn codec_args(self) -> &'static [&'static str] {
        match self {
            Format::Mp4 => &[
                "-c:v",
                "libx264",
                "-preset",
                "veryfast",
                "-crf",
                "23",
                "-pix_fmt",
                "yuv420p",
                "-c:a",
                "aac",
                "-b:a",
                "160k",
                "-movflags",
                "+faststart",
            ],
            Format::Mkv => &[
                "-c:v", "libx264", "-preset", "veryfast", "-crf", "23", "-pix_fmt", "yuv420p",
                "-c:a", "libopus", "-b:a", "128k",
            ],
            Format::Webm => &[
                "-c:v",
                "libvpx-vp9",
                "-deadline",
                "realtime",
                "-cpu-used",
                "8",
                "-row-mt",
                "1",
                "-b:v",
                "0",
                "-crf",
                "32",
                "-pix_fmt",
                "yuv420p",
                "-c:a",
                "libopus",
                "-b:a",
                "128k",
            ],
            Format::Wav => &["-c:a", "pcm_s16le"],
            Format::Flac => &["-c:a", "flac"],
            Format::Mp3 => &["-c:a", "libmp3lame", "-q:a", "2"],
            Format::Opus => &["-c:a", "libopus", "-b:a", "128k"],
            Format::M4a => &["-c:a", "aac", "-b:a", "160k", "-movflags", "+faststart"],
            Format::Mka => &["-c:a", "libopus", "-b:a", "96k"],
        }
    }
}

impl std::fmt::Display for Format {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.ext())
    }
}

impl std::str::FromStr for Format {
    type Err = Error;
    fn from_str(s: &str) -> Result<Format> {
        let s = s.trim().trim_start_matches('.').to_lowercase();
        Format::VIDEO
            .into_iter()
            .chain(Format::AUDIO)
            .find(|f| f.ext() == s)
            .ok_or_else(|| {
                Error::Invalid(format!(
                    "formato '{s}' não existe (vídeo: mp4, mkv, webm; áudio: wav, flac, mp3, opus, m4a)"
                ))
            })
    }
}

/// De onde vem o som.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase", tag = "kind", content = "node")]
pub enum Audio {
    /// A entrada padrão do sistema na hora de começar.
    Default,
    /// Um nó do PipeWire pelo `node.name`.
    Node(String),
    /// Vídeo mudo.
    None,
    /// Todos os microfones USB ao mesmo tempo, cada um na sua trilha:
    /// `(node.name, título da trilha)`. Só na gravação do PC.
    All(Vec<(String, String)>),
}

impl Audio {
    /// Interpreta a escolha do usuário: `padrao`, `limpo`, `nenhum`, `todos` ou
    /// um microfone (placa, apelido, vid:pid ou trecho do nome).
    pub fn parse(sel: Option<&str>) -> Result<Audio> {
        let Some(s) = sel.map(|s| s.trim().to_lowercase()) else {
            return Ok(Audio::Default);
        };
        match s.as_str() {
            "" | "padrao" | "padrão" | "default" => Ok(Audio::Default),
            "nenhum" | "none" | "sem" | "mudo" => Ok(Audio::None),
            "todos" | "all" | "tudo" => Audio::every(),
            "limpo" | "clean" => {
                if !clean::status().active {
                    return Err(Error::Invalid(
                        "o microfone limpo está desligado (emeetctl mic clean on)".into(),
                    ));
                }
                Ok(Audio::Node(clean::NODE.into()))
            }
            _ => {
                let d = mic::find(Some(&s))?;
                let (_, node) = PipeWire::read()?.source_for_card(d.card).ok_or_else(|| {
                    Error::Invalid(format!("{} não aparece no PipeWire", d.label()))
                })?;
                Ok(Audio::Node(node))
            }
        }
    }

    /// Todos os microfones USB, ou a entrada padrão se não há nenhum: o que a
    /// gravação do PC usa quando ninguém escolhe.
    pub fn every_or_default() -> Audio {
        Audio::every().unwrap_or(Audio::Default)
    }

    /// Os microfones USB que aparecem no PipeWire, um por trilha.
    fn every() -> Result<Audio> {
        let pw = PipeWire::read()?;
        let mics: Vec<(String, String)> = mic::list()
            .into_iter()
            .filter_map(|d| {
                let (_, node) = pw.source_for_card(d.card)?;
                Some((node, mic_track(&d.short())))
            })
            .collect();
        if mics.is_empty() {
            return Err(Error::NotFound("microfone USB no PipeWire"));
        }
        Ok(Audio::All(mics))
    }

    /// As entradas do pulse, com o título de cada trilha.
    fn sources(&self) -> Vec<(&str, &str)> {
        match self {
            Audio::Default => vec![("default", TRACK_MIC)],
            Audio::Node(n) => vec![(n.as_str(), TRACK_MIC)],
            Audio::None => vec![],
            Audio::All(v) => v.iter().map(|(n, t)| (n.as_str(), t.as_str())).collect(),
        }
    }

    fn pulse_name(&self) -> Option<&str> {
        match self {
            Audio::Default => Some("default"),
            Audio::Node(n) => Some(n),
            Audio::None | Audio::All(_) => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Options {
    pub format: Format,
    pub audio: Audio,
    /// Arquivo de saída; sem ele, `~/Vídeos` ou `~/Música` com data e hora no nome.
    pub output: Option<PathBuf>,
    /// Para sozinho depois de N segundos.
    pub seconds: Option<u32>,
    /// Nó de vídeo que não pode ser usado (a prévia de quem chama já está nele).
    pub avoid: Option<PathBuf>,
}

impl Options {
    pub fn new(format: Format) -> Options {
        Options {
            format,
            audio: Audio::Default,
            output: None,
            seconds: None,
            avoid: None,
        }
    }
}

/// Estado de uma gravação, para JSON (CLI e MCP).
#[derive(Debug, Clone, Serialize)]
pub struct RecordingStatus {
    pub path: String,
    pub format: Format,
    pub seconds: f64,
    /// Nó de vídeo lido (`/dev/videoN`) ou a tela (`:1`), se for vídeo.
    pub video: Option<String>,
    pub audio: Audio,
    /// Grava também o som que sai do computador (gravação do PC).
    pub system: bool,
}

/// Gravação do PC: o som do sistema e o microfone, e a tela se `video`.
#[derive(Debug, Clone)]
pub struct PcOptions {
    /// Grava a tela (X11) num MKV; sem isso, só áudio num MKA.
    pub video: bool,
    /// O que gravar da tela, lado a lado se for mais de um; vazio = tela inteira.
    pub targets: Vec<Target>,
    /// O som que sai do computador (chamada, vídeo, música).
    pub system: bool,
    /// O microfone; `Audio::None` deixa só o sistema.
    pub mic: Audio,
    /// Trilhas que começam mudas, pelo título ([`PcOptions::tracks`]).
    pub muted: Vec<String>,
    pub output: Option<PathBuf>,
    pub seconds: Option<u32>,
    /// Quadros por segundo da tela.
    pub fps: u32,
}

impl Default for PcOptions {
    fn default() -> PcOptions {
        PcOptions {
            video: false,
            targets: vec![],
            system: true,
            mic: Audio::Default,
            muted: vec![],
            output: None,
            seconds: None,
            fps: 15,
        }
    }
}

impl PcOptions {
    /// As fontes de som, na ordem: o nome no pulse e o título da trilha.
    fn sources(&self) -> Vec<(&str, &str)> {
        let mut v = self.mic.sources();
        if self.system {
            // o monitor da saída padrão: tudo o que o computador está tocando
            v.push(("@DEFAULT_MONITOR@", TRACK_SYSTEM));
        }
        v
    }

    /// Emudece desde o começo a trilha com este trecho no título.
    pub fn mute(&mut self, piece: &str) -> Result<()> {
        let title = find_track(self.tracks(), piece)?;
        self.muted.push(title);
        Ok(())
    }

    /// O título de cada trilha de som, sem a mistura.
    pub fn tracks(&self) -> Vec<String> {
        self.sources().iter().map(|(_, t)| t.to_string()).collect()
    }

    pub fn format(&self) -> Format {
        if self.video {
            Format::Mkv
        } else {
            Format::Mka
        }
    }
}

/// Nome da trilha de áudio, na ordem em que entram no arquivo: o microfone
/// primeiro, depois o sistema. A transcrição usa esse nome para dizer quem falou.
pub const TRACK_MIC: &str = "Microfone";
pub const TRACK_SYSTEM: &str = "Sistema";

/// Título da trilha de um microfone, quando são vários.
pub fn mic_track(short: &str) -> String {
    format!("{TRACK_MIC} · {short}")
}

/// Todas as fontes misturadas numa trilha só, a primeira do arquivo: é a que
/// um player comum toca. A transcrição pula esta e usa as separadas.
pub const TRACK_ALL: &str = "Tudo";

/// A tela do X11 (`$DISPLAY`). No Wayland o x11grab só vê janelas do XWayland.
pub fn screen() -> Result<String> {
    if std::env::var("XDG_SESSION_TYPE").is_ok_and(|t| t == "wayland") {
        return Err(Error::Invalid(
            "gravar a tela precisa de uma sessão X11 (no Wayland, só áudio)".into(),
        ));
    }
    std::env::var("DISPLAY")
        .ok()
        .filter(|d| !d.is_empty())
        .ok_or_else(|| Error::Invalid("sem $DISPLAY: não há tela X11 para gravar".into()))
}

/// Nó de vídeo para gravar. Com a câmera virtual ligada, a primeira saída livre,
/// na ordem: as do meio (feitas para gravar), a principal ("emeetctl Camera", a
/// das chamadas) e por último a da prévia. Sem ela, a câmera física.
pub fn video_source(avoid: Option<&Path>) -> Result<PathBuf> {
    if virtualcam::service_active() {
        let free = |p: &Path| Some(p) != avoid && virtualcam::readers(p).is_empty();
        let outs = virtualcam::find_devices();
        let n = outs.len();
        let mut order: Vec<usize> = (1..n.saturating_sub(1)).collect();
        order.push(0);
        if n > 1 {
            order.push(n - 1);
        }
        return order
            .into_iter()
            .filter_map(|i| outs.get(i))
            .find(|p| free(p))
            .cloned()
            .ok_or_else(|| {
                Error::Invalid("todas as saídas da câmera virtual estão em uso".into())
            });
    }
    let cam = crate::find()?.video.ok_or(Error::NotFound("nó de vídeo"))?;
    if Some(cam.as_path()) == avoid {
        return Err(Error::Invalid(
            "a prévia está usando a câmera: pause a prévia ou ligue a câmera virtual".into(),
        ));
    }
    match crate::describe_users(&crate::camera_users(&cam)) {
        Some(who) => Err(Error::Invalid(format!(
            "a câmera está em uso por {who}: ligue a câmera virtual para gravar ao mesmo tempo"
        ))),
        None => Ok(cam),
    }
}

/// Pasta padrão: a de vídeos ou a de música do usuário (XDG), criada se faltar.
pub fn default_dir(video: bool) -> PathBuf {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default();
    let kind = if video { "VIDEOS" } else { "MUSIC" };
    let xdg = Command::new("xdg-user-dir")
        .arg(kind)
        .output()
        .ok()
        .map(|o| PathBuf::from(String::from_utf8_lossy(&o.stdout).trim()))
        // sem a pasta configurada, o xdg-user-dir devolve a própria home
        .filter(|p| p.is_absolute() && *p != home);
    xdg.unwrap_or_else(|| home.join(if video { "Videos" } else { "Music" }))
}

/// `emeetctl-2026-10-17_23-41-05.mp4`, na hora local.
fn file_name(format: Format) -> String {
    stamped("emeetctl", format)
}

fn stamped(prefix: &str, format: Format) -> String {
    let now = unsafe { libc::time(std::ptr::null_mut()) };
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe { libc::localtime_r(&now, &mut tm) };
    format!(
        "{prefix}-{:04}-{:02}-{:02}_{:02}-{:02}-{:02}.{}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec,
        format.ext()
    )
}

/// Linha de comando do ffmpeg (sem o binário).
fn ffmpeg_args(o: &Options, video: Option<(&Path, bool)>, path: &Path) -> Vec<String> {
    let mut a: Vec<String> = ["-hide_banner", "-loglevel", "error", "-nostats", "-n"]
        .map(String::from)
        .to_vec();
    if let Some((dev, is_virtual)) = video {
        a.extend(["-thread_queue_size", "512", "-f", "v4l2"].map(String::from));
        if !is_virtual {
            // a câmera física: MJPEG, o formato em que o zoom vale
            a.extend(["-input_format", "mjpeg"].map(String::from));
        }
        a.extend([
            "-video_size".into(),
            format!("{}x{}", virtualcam::WIDTH, virtualcam::HEIGHT),
            "-framerate".into(),
            virtualcam::FPS.to_string(),
            // relógio de parede nos dois lados: é o que o pulse usa, e assim
            // som e imagem saem alinhados
            "-use_wallclock_as_timestamps".into(),
            "1".into(),
            "-i".into(),
            dev.display().to_string(),
        ]);
    }
    if let Some(src) = o.audio.pulse_name() {
        a.extend(
            [
                "-thread_queue_size",
                "512",
                "-f",
                "pulse",
                "-name",
                "emeetctl",
                "-stream_name",
                "Gravação",
                "-i",
                src,
            ]
            .map(String::from),
        );
    }
    if let Some(s) = o.seconds {
        a.extend(["-t".into(), s.to_string()]);
    }
    a.extend(o.format.codec_args().iter().map(|s| s.to_string()));
    a.push(path.display().to_string());
    a
}

/// De onde o ffmpeg tira a imagem da gravação do PC.
#[derive(Debug, Clone, Copy)]
enum Picture<'a> {
    /// A tela inteira do X11 (`:1`), lida por ele mesmo.
    Display(&'a str),
    /// Quadros crus deste tamanho, no descritor [`FRAMES_FD`].
    Frames(u32, u32),
}

/// O descritor por onde o ffmpeg recebe os quadros (alto, para não pisar nos da casa).
const FRAMES_FD: i32 = 100;

/// Linha de comando do ffmpeg da gravação do PC. `screen` é a imagem e
/// `h264` o codificador do vídeo (`h264_nvenc` na GPU NVIDIA, ou `libx264`).
fn pc_args(
    o: &PcOptions,
    screen: Option<Picture>,
    h264: &str,
    zero: Duration,
    path: &Path,
) -> Vec<String> {
    let mut a: Vec<String> = ["-hide_banner", "-loglevel", "error", "-nostats", "-n"]
        .map(String::from)
        .to_vec();
    // As fontes abrem uma depois da outra, e o ffmpeg contaria o tempo de cada
    // uma a partir da primeira amostra dela: com dois microfones, o som do PC
    // saía 0,3 s adiantado. Todas marcam a hora do relógio; contando a partir
    // do mesmo instante, saem alinhadas.
    let offset = format!("-{}.{:06}", zero.as_secs(), zero.subsec_micros());
    let aligned = ["-itsoffset".to_string(), offset];
    a.push("-copyts".into());
    if screen.is_some() {
        a.extend(aligned.clone());
    }
    match screen {
        Some(Picture::Display(display)) => a.extend([
            "-thread_queue_size".into(),
            "512".into(),
            "-f".into(),
            "x11grab".into(),
            "-framerate".into(),
            o.fps.to_string(),
            "-draw_mouse".into(),
            "1".into(),
            "-i".into(),
            display.into(),
        ]),
        Some(Picture::Frames(w, h)) => a.extend([
            // fila curta: cada quadro cru tem dezenas de MB
            "-thread_queue_size".into(),
            "4".into(),
            "-f".into(),
            "rawvideo".into(),
            "-pixel_format".into(),
            "bgr0".into(),
            "-video_size".into(),
            format!("{w}x{h}"),
            "-framerate".into(),
            o.fps.to_string(),
            // o quadro vale a hora em que chega, como o som
            "-use_wallclock_as_timestamps".into(),
            "1".into(),
            "-i".into(),
            // não `pipe:`: com ela o ffmpeg deixa de ouvir o `q` que o para
            format!("/dev/fd/{FRAMES_FD}"),
        ]),
        None => {}
    }
    let tracks = o.sources();
    for (src, title) in &tracks {
        a.extend(aligned.clone());
        a.extend(
            [
                "-thread_queue_size",
                "512",
                "-f",
                "pulse",
                "-name",
                "emeetctl",
                "-stream_name",
                title,
                "-i",
                src,
            ]
            .map(String::from),
        );
    }
    let first_audio = usize::from(screen.is_some());
    if screen.is_some() {
        a.extend(["-map", "0:v"].map(String::from));
    }
    // Com mais de uma fonte, a primeira trilha é a mistura de todas: o player
    // toca a primeira e só ela, e assim quem ouve escuta tudo junto.
    let mixed = tracks.len() > 1;
    // silêncio até a fonte começar, e onde ela falhar: a mistura não olha a hora
    let sync = "aresample=async=1:first_pts=0";
    let n = tracks.len();
    let mut graph: Vec<String> = (0..n)
        .map(|i| {
            let input = first_audio + i;
            // o mudo é um volume com nome, que dá para mudar gravando
            let on = u8::from(!o.muted.iter().any(|m| m == tracks[i].1));
            let split = if mixed {
                format!(",asplit[m{i}]")
            } else {
                String::new()
            };
            format!("[{input}:a]volume@s{i}={on},{sync}{split}[t{i}]")
        })
        .collect();
    if mixed {
        let inputs: String = (0..n).map(|i| format!("[m{i}]")).collect();
        graph.push(format!(
            "{inputs}amix=inputs={n}:duration=longest:normalize=0[tudo]"
        ));
    }
    a.extend(["-filter_complex".into(), graph.join(";")]);
    if mixed {
        a.extend(["-map", "[tudo]"].map(String::from));
    }
    for i in 0..n {
        a.extend(["-map".into(), format!("[t{i}]")]);
    }
    let titles = mixed
        .then_some(TRACK_ALL)
        .into_iter()
        .chain(tracks.iter().map(|(_, t)| *t));
    for (i, title) in titles.enumerate() {
        a.extend([format!("-metadata:s:a:{i}"), format!("title={title}")]);
        if mixed {
            let d = if i == 0 { "default" } else { "0" };
            a.extend([format!("-disposition:a:{i}"), d.into()]);
        }
    }
    if let Some(s) = o.seconds {
        a.extend(["-t".into(), s.to_string()]);
    }
    if let Some(Picture::Frames(w, h)) = screen {
        // quadro que atrasou é repetido: a imagem não corre na frente do som
        a.extend(["-r".into(), o.fps.to_string()]);
        // e se o emeetctl morrer, os quadros acabam e o arquivo fecha sozinho,
        // em vez de os microfones seguirem gravando
        a.extend(["-vsync", "cfr", "-shortest"].map(String::from));
        let max = capture::MAX_SIDE;
        if w > max || h > max {
            a.extend([
                "-vf".into(),
                format!(
                    "scale={max}:{max}:force_original_aspect_ratio=decrease:force_divisible_by=2"
                ),
            ]);
        }
    }
    if screen.is_some() {
        a.extend(["-c:v".into(), h264.into()]);
        a.extend(
            match h264 {
                "h264_nvenc" => ["-preset", "p4", "-cq", "30"],
                _ => ["-preset", "veryfast", "-crf", "28"],
            }
            .map(String::from),
        );
        a.extend(["-pix_fmt", "yuv420p"].map(String::from));
    }
    a.extend(Format::Mka.codec_args().iter().map(|s| s.to_string()));
    a.push(path.display().to_string());
    a
}

/// A trilha com este trecho no título (`s600l`, `yeti`, `sistema`). Trecho que
/// serve em mais de uma é erro, para não emudecer a errada.
pub fn find_track(tracks: Vec<String>, piece: &str) -> Result<String> {
    let wanted = piece.trim().to_lowercase();
    let mut found: Vec<&String> = tracks
        .iter()
        .filter(|t| !wanted.is_empty() && t.to_lowercase().contains(&wanted))
        .collect();
    match (found.pop(), found.is_empty()) {
        (Some(t), true) => Ok(t.clone()),
        _ => Err(Error::Invalid(format!(
            "'{piece}' não indica uma trilha só (há {})",
            tracks.join(", ")
        ))),
    }
}

/// `c` é a tecla do ffmpeg que manda um comando a um filtro; `-1` é "agora".
fn mute_command(track: usize, muted: bool) -> String {
    format!("cvolume@s{track} -1 volume {}\n", u8::from(!muted))
}

pub struct Recorder {
    child: Child,
    stdin: Option<ChildStdin>,
    path: PathBuf,
    format: Format,
    audio: Audio,
    /// Nó de vídeo (`/dev/videoN`) ou tela (`:1`).
    video: Option<String>,
    system: bool,
    /// Trilhas da gravação do PC e se estão mudas.
    tracks: Vec<(String, bool)>,
    started: Instant,
    stderr: Arc<Mutex<String>>,
    done: bool,
}

impl Recorder {
    /// Começa a gravar. Volta com erro se o ffmpeg não conseguir abrir as fontes.
    pub fn start(o: &Options) -> Result<Recorder> {
        if !o.format.has_video() && o.audio == Audio::None {
            return Err(Error::Invalid("gravar só áudio sem nenhum áudio?".into()));
        }
        if matches!(o.audio, Audio::All(_)) {
            return Err(Error::Invalid(
                "todos os microfones juntos só na gravação do PC (emeetctl pc -m todos)".into(),
            ));
        }
        let video = match o.format.has_video() {
            true => Some(video_source(o.avoid.as_deref())?),
            false => None,
        };
        let is_virtual = video
            .as_ref()
            .is_some_and(|v| virtualcam::find_devices().contains(v));
        let path = match &o.output {
            Some(p) => p.clone(),
            None => {
                let dir = default_dir(o.format.has_video());
                std::fs::create_dir_all(&dir)?;
                dir.join(file_name(o.format))
            }
        };
        let args = ffmpeg_args(o, video.as_deref().map(|v| (v, is_virtual)), &path);
        Recorder::spawn(
            &args,
            path,
            o.format,
            o.audio.clone(),
            video.map(|v| v.display().to_string()),
            false,
        )
    }

    /// Começa a gravar o PC: o som do sistema e o microfone em trilhas
    /// separadas, e a tela se `o.video`. O vídeo sai pela GPU (NVENC) quando dá.
    pub fn start_pc(o: &PcOptions) -> Result<Recorder> {
        if !o.system && o.mic == Audio::None {
            return Err(Error::Invalid(
                "sem som do sistema e sem microfone não há o que gravar".into(),
            ));
        }
        if !o.video && !o.targets.is_empty() {
            return Err(Error::Invalid(
                "escolher janela, monitor ou área só vale gravando a tela".into(),
            ));
        }
        let display = match o.video {
            true => Some(screen()?),
            false => None,
        };
        let chosen = !o.targets.is_empty() && o.targets != [Target::Screen];
        let shown = match (&display, chosen) {
            (Some(_), true) => {
                let all = capture::targets()?;
                let names: Vec<String> = o.targets.iter().map(|t| all.label(t)).collect();
                Some(names.join(" + "))
            }
            (d, _) => d.clone(),
        };
        let format = o.format();
        let path = match &o.output {
            Some(p) => p.clone(),
            None => {
                let dir = default_dir(o.video);
                std::fs::create_dir_all(&dir)?;
                dir.join(stamped("pc", format))
            }
        };
        if path.exists() {
            return Err(Error::Invalid(format!("{} já existe", path.display())));
        }
        let start = |h264: &str| {
            let grabber = match chosen {
                true => Some(Grabber::new(&o.targets)?),
                false => None,
            };
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default();
            let picture = match (&grabber, &display) {
                (Some(g), _) => Some(Picture::Frames(g.size().0, g.size().1)),
                (None, d) => d.as_deref().map(Picture::Display),
            };
            Recorder::spawn_with(
                &pc_args(o, picture, h264, now, &path),
                path.clone(),
                format,
                o.mic.clone(),
                shown.clone(),
                o.system,
                grabber.map(|g| (g, o.fps)),
            )
        };
        let started = match start("h264_nvenc") {
            // sem GPU NVIDIA (ou sem NVENC no ffmpeg): codifica na CPU
            Err(_) if display.is_some() => {
                // o ffmpeg abre o arquivo antes de iniciar o codificador
                let _ = std::fs::remove_file(&path);
                start("libx264")
            }
            r => r,
        };
        started.map(|mut r| {
            r.tracks = o.tracks().into_iter().map(|t| (t, false)).collect();
            for (title, muted) in &mut r.tracks {
                *muted = o.muted.contains(title);
            }
            r
        })
    }

    fn spawn(
        args: &[String],
        path: PathBuf,
        format: Format,
        audio: Audio,
        video: Option<String>,
        system: bool,
    ) -> Result<Recorder> {
        Recorder::spawn_with(args, path, format, audio, video, system, None)
    }

    /// Como [`Recorder::spawn`], com os quadros da tela indo por [`FRAMES_FD`].
    fn spawn_with(
        args: &[String],
        path: PathBuf,
        format: Format,
        audio: Audio,
        video: Option<String>,
        system: bool,
        frames: Option<(Grabber, u32)>,
    ) -> Result<Recorder> {
        if path.exists() {
            return Err(Error::Invalid(format!("{} já existe", path.display())));
        }
        let mut command = Command::new("ffmpeg");
        let frames = match frames {
            Some((g, fps)) => {
                let (reader, writer) = std::io::pipe()?;
                let fd = reader.as_raw_fd();
                unsafe {
                    command.pre_exec(move || match libc::dup2(fd, FRAMES_FD) {
                        -1 => Err(std::io::Error::last_os_error()),
                        // já era ele: o dup2 não faz nada, e ele fecharia no exec
                        _ if fd == FRAMES_FD => match libc::fcntl(fd, libc::F_SETFD, 0) {
                            -1 => Err(std::io::Error::last_os_error()),
                            _ => Ok(()),
                        },
                        _ => Ok(()),
                    });
                }
                Some((g, fps, reader, writer))
            }
            None => None,
        };
        let mut child = command
            .args(args)
            // grupo próprio: o Ctrl+C do terminal não chega nele, quem para é o `q`
            .process_group(0)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| match e.kind() {
                std::io::ErrorKind::NotFound => {
                    Error::Invalid("ffmpeg não encontrado: sudo apt install ffmpeg".into())
                }
                _ => Error::Io(e),
            })?;
        if let Some((g, fps, reader, writer)) = frames {
            // a ponta de leitura fica só com o ffmpeg: quando ele sai, a
            // escrita falha e a thread termina
            drop(reader);
            std::thread::spawn(move || capture::feed(g, fps, writer));
        }
        let stderr = Arc::new(Mutex::new(String::new()));
        if let Some(mut err) = child.stderr.take() {
            let buf = stderr.clone();
            std::thread::spawn(move || {
                let mut s = String::new();
                let _ = err.read_to_string(&mut s);
                *buf.lock().unwrap() = s;
            });
        }
        let mut rec = Recorder {
            stdin: child.stdin.take(),
            child,
            path,
            format,
            audio,
            video,
            system,
            tracks: vec![],
            started: Instant::now(),
            stderr,
            done: false,
        };
        // Câmera ocupada, nó inexistente, arquivo que já existe: o ffmpeg cai logo.
        let deadline = Instant::now() + Duration::from_millis(600);
        while Instant::now() < deadline {
            if let Some(r) = rec.finished() {
                r?;
                return Err(Error::Invalid("o ffmpeg terminou logo ao começar".into()));
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        Ok(rec)
    }

    /// Trilhas da gravação do PC, pelo título, e se estão mudas.
    pub fn tracks(&self) -> &[(String, bool)] {
        &self.tracks
    }

    /// Emudece ou religa uma trilha sem parar de gravar. Vale só para esta
    /// gravação: o microfone segue ligado para os outros programas. (O mudo do
    /// PipeWire não serve: ele é lembrado e as próximas gravações sairiam mudas.)
    pub fn set_muted(&mut self, title: &str, muted: bool) -> Result<()> {
        let i = self.tracks.iter().position(|(t, _)| t == title);
        let i = i.ok_or_else(|| Error::Invalid(format!("trilha '{title}' não existe")))?;
        let stdin = self.stdin.as_mut();
        let stdin = stdin.ok_or_else(|| Error::Invalid("a gravação já parou".into()))?;
        stdin.write_all(mute_command(i, muted).as_bytes())?;
        self.tracks[i].1 = muted;
        Ok(())
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn format(&self) -> Format {
        self.format
    }

    /// Nó de vídeo que a gravação está lendo (ou a tela, na gravação do PC).
    pub fn video(&self) -> Option<&Path> {
        self.video.as_deref().map(Path::new)
    }

    pub fn elapsed(&self) -> Duration {
        self.started.elapsed()
    }

    pub fn status(&self) -> RecordingStatus {
        RecordingStatus {
            path: self.path.display().to_string(),
            format: self.format,
            seconds: self.elapsed().as_secs_f64(),
            video: self.video.clone(),
            audio: self.audio.clone(),
            system: self.system,
        }
    }

    /// Terminou sozinha (fim do tempo ou erro)? `None` enquanto grava.
    pub fn finished(&mut self) -> Option<Result<PathBuf>> {
        if self.done {
            return None;
        }
        let status = self.child.try_wait().ok()??;
        self.done = true;
        Some(self.outcome(status))
    }

    fn outcome(&self, status: std::process::ExitStatus) -> Result<PathBuf> {
        if status.success() {
            return Ok(self.path.clone());
        }
        // o leitor de stderr termina junto com o processo
        std::thread::sleep(Duration::from_millis(50));
        let err = self.stderr.lock().unwrap();
        let last = err.lines().rfind(|l| !l.trim().is_empty()).unwrap_or("");
        Err(Error::Invalid(format!("a gravação falhou: ffmpeg: {last}")))
    }

    /// Para e fecha o arquivo. Devolve o caminho dele.
    pub fn stop(mut self) -> Result<PathBuf> {
        self.finish()
    }

    fn finish(&mut self) -> Result<PathBuf> {
        if self.done {
            return Ok(self.path.clone());
        }
        // `q` é o "parar" do ffmpeg: ele grava o índice e fecha o contêiner.
        if let Some(mut s) = self.stdin.take() {
            let _ = s.write_all(b"q");
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        let status = loop {
            if let Some(st) = self.child.try_wait()? {
                break st;
            }
            if Instant::now() > deadline {
                let _ = self.child.kill();
                break self.child.wait()?;
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        self.done = true;
        self.outcome(status)
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        let _ = self.finish();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ZERO: Duration = Duration::from_micros(1_000_250);

    #[test]
    fn formats_round_trip() {
        for f in Format::VIDEO.into_iter().chain(Format::AUDIO) {
            assert_eq!(f.ext().parse::<Format>().unwrap(), f);
            assert_eq!(f.has_video(), Format::VIDEO.contains(&f));
        }
        assert_eq!(".MP4".parse::<Format>().unwrap(), Format::Mp4);
        assert!("avi".parse::<Format>().is_err());
    }

    #[test]
    fn video_from_the_virtual_camera_has_no_mjpeg_flag() {
        let mut o = Options::new(Format::Mp4);
        o.seconds = Some(5);
        let a = ffmpeg_args(
            &o,
            Some((Path::new("/dev/video4"), true)),
            Path::new("/x.mp4"),
        );
        let s = a.join(" ");
        assert!(!s.contains("mjpeg"));
        assert!(s.contains("-f v4l2 -video_size 1280x720 -framerate 30"));
        assert!(s.contains("-f pulse -name emeetctl -stream_name Gravação -i default"));
        assert!(s.contains("-t 5 -c:v libx264"));
        assert!(s.ends_with("+faststart /x.mp4"));

        let cam = ffmpeg_args(
            &o,
            Some((Path::new("/dev/video1"), false)),
            Path::new("/x.mp4"),
        );
        assert!(cam.join(" ").contains("-input_format mjpeg"));
    }

    #[test]
    fn audio_only_and_mute_video() {
        let mut o = Options::new(Format::Opus);
        o.audio = Audio::Node("emeetctl-clean".into());
        let a = ffmpeg_args(&o, None, Path::new("/x.opus")).join(" ");
        assert!(!a.contains("v4l2"));
        assert!(a.contains("-i emeetctl-clean -c:a libopus"));

        let mut o = Options::new(Format::Webm);
        o.audio = Audio::None;
        let a = ffmpeg_args(
            &o,
            Some((Path::new("/dev/video4"), true)),
            Path::new("/x.webm"),
        );
        assert!(!a.join(" ").contains("pulse"));
    }

    #[test]
    fn pc_audio_only_puts_mic_and_system_in_separate_tracks() {
        let o = PcOptions::default();
        assert_eq!(o.format(), Format::Mka);
        let a = pc_args(&o, None, "h264_nvenc", ZERO, Path::new("/x.mka")).join(" ");
        assert!(!a.contains("x11grab"));
        assert!(a.contains("-stream_name Microfone -i default"));
        assert!(a.contains("-stream_name Sistema -i @DEFAULT_MONITOR@"));
        assert!(a.contains("-filter_complex [0:a]volume@s0=1,aresample=async=1:first_pts=0,asplit[m0][t0];[1:a]volume@s1=1,aresample=async=1:first_pts=0,asplit[m1][t1];[m0][m1]amix=inputs=2:duration=longest:normalize=0[tudo] -map [tudo] -map [t0] -map [t1]"));
        assert!(a.contains("-metadata:s:a:0 title=Tudo -disposition:a:0 default"));
        assert!(a.contains("-metadata:s:a:1 title=Microfone -disposition:a:1 0"));
        assert!(a.contains("-metadata:s:a:2 title=Sistema -disposition:a:2 0"));
        assert!(!a.contains("-c:v"));
        assert!(a.ends_with("-c:a libopus -b:a 96k /x.mka"));
    }

    #[test]
    fn pc_with_every_microphone_gives_each_one_a_track() {
        let o = PcOptions {
            mic: Audio::All(vec![
                ("yeti".into(), "Microfone · Yeti Nano".into()),
                ("s600l".into(), "Microfone · S600L (câmera)".into()),
            ]),
            ..PcOptions::default()
        };
        let a = pc_args(&o, None, "h264_nvenc", ZERO, Path::new("/x.mka")).join(" ");
        assert!(a.contains("-stream_name Microfone · Yeti Nano -i yeti"));
        assert!(a.contains("-stream_name Microfone · S600L (câmera) -i s600l"));
        assert!(a.contains("-stream_name Sistema -i @DEFAULT_MONITOR@"));
        assert!(a.contains("amix=inputs=3"));
        assert!(a.contains("-map [tudo] -map [t0] -map [t1] -map [t2]"));
        assert!(a.contains("-metadata:s:a:3 title=Sistema"));
    }

    #[test]
    fn every_microphone_is_refused_outside_the_pc_recording() {
        let mut o = Options::new(Format::Mp3);
        o.audio = Audio::All(vec![("yeti".into(), "Microfone · Yeti Nano".into())]);
        assert!(Recorder::start(&o).is_err());
    }

    #[test]
    fn pc_with_screen_maps_video_first() {
        let o = PcOptions {
            video: true,
            mic: Audio::None,
            seconds: Some(3),
            ..PcOptions::default()
        };
        assert_eq!(o.format(), Format::Mkv);
        let a = pc_args(
            &o,
            Some(Picture::Display(":1")),
            "h264_nvenc",
            ZERO,
            Path::new("/x.mkv"),
        )
        .join(" ");
        assert!(a.contains("-f x11grab -framerate 15 -draw_mouse 1 -i :1"));
        assert!(a.contains("-map 0:v -filter_complex [1:a]volume@s0=1,aresample=async=1:first_pts=0[t0] -map [t0] -metadata:s:a:0 title=Sistema"));
        assert!(a.contains("-t 3 -c:v h264_nvenc -preset p4 -cq 30"));
        let cpu = pc_args(
            &o,
            Some(Picture::Display(":1")),
            "libx264",
            ZERO,
            Path::new("/x.mkv"),
        )
        .join(" ");
        assert!(cpu.contains("-c:v libx264 -preset veryfast -crf 28"));
    }

    #[test]
    fn pc_with_chosen_targets_reads_raw_frames_and_fits_the_encoder() {
        let o = PcOptions {
            video: true,
            targets: vec![Target::Window { id: 1 }],
            ..PcOptions::default()
        };
        let args = |w, h| {
            let p = Some(Picture::Frames(w, h));
            pc_args(&o, p, "h264_nvenc", ZERO, Path::new("/x.mkv")).join(" ")
        };
        let a = args(800, 600);
        assert!(!a.contains("x11grab") && !a.contains("scale="));
        assert!(a.contains("-f rawvideo -pixel_format bgr0 -video_size 800x600"));
        assert!(a.contains("-i /dev/fd/100"));
        // imagem, microfone e sistema contam do mesmo instante
        assert!(a.contains("-copyts"));
        assert_eq!(a.matches("-itsoffset -1.000250").count(), 3);
        assert!(a.contains("-map 0:v -filter_complex [1:a]"));
        assert!(a.contains("-r 15 -vsync cfr -shortest -c:v h264_nvenc"));
        assert!(args(5120, 2160).contains("-vf scale=4096:4096"));
    }

    #[test]
    fn muted_tracks_start_silent_and_change_while_recording() {
        let o = PcOptions {
            muted: vec![TRACK_MIC.into()],
            ..PcOptions::default()
        };
        assert_eq!(o.tracks(), [TRACK_MIC, TRACK_SYSTEM]);
        assert_eq!(find_track(o.tracks(), "sist").unwrap(), TRACK_SYSTEM);
        assert!(find_track(o.tracks(), "m").is_err());
        assert!(find_track(o.tracks(), "yeti").is_err());
        let a = pc_args(&o, None, "h264_nvenc", ZERO, Path::new("/x.mka")).join(" ");
        assert!(a.contains("[0:a]volume@s0=0,") && a.contains("[1:a]volume@s1=1,"));
        assert_eq!(mute_command(1, true), "cvolume@s1 -1 volume 0\n");
        assert_eq!(mute_command(0, false), "cvolume@s0 -1 volume 1\n");
    }

    #[test]
    fn choosing_a_target_without_video_is_refused() {
        let o = PcOptions {
            targets: vec![Target::Screen],
            ..PcOptions::default()
        };
        assert!(Recorder::start_pc(&o).is_err());
    }

    #[test]
    fn file_names_carry_the_extension() {
        let n = file_name(Format::Flac);
        assert!(n.starts_with("emeetctl-20") && n.ends_with(".flac"), "{n}");
        assert_eq!(n.len(), "emeetctl-2026-10-17_23-41-05.flac".len());
    }
}
