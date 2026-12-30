//! Servidor MCP por stdio (JSON-RPC 2.0, uma mensagem por linha).
//! Cada chamada abre o dispositivo, age e fecha: a câmera pode ser desconectada entre chamadas.

use emeetctl_core::record::{self, Audio, Options, PcOptions, Recorder};
use emeetctl_core::{capture, light, ControlKind, Light, Mic, Mode, Target, Video};
use serde_json::{json, Value};
use std::io::{BufRead, Write};
use std::sync::Mutex;

const PROTOCOL_VERSION: &str = "2025-06-18";

fn tools() -> Value {
    json!([
        {
            "name": "get_status",
            "description": "Lê o estado da câmera EMEET S600L: dados do dispositivo (produto, serial, firmware, programas usando a câmera agora em in_use_by), da luz (fill light e anel RGB ligados, modo, cor, brilho) e do microfone (ganho, mudo, padrão).",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "set_light_power",
            "description": "Liga ou desliga a luz. target 'ambient' = anel RGB; 'fill' = luz de preenchimento inteira.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "target": { "type": "string", "enum": ["ambient", "fill"] },
                    "on": { "type": "boolean" }
                },
                "required": ["target", "on"]
            }
        },
        {
            "name": "set_light_color",
            "description": "Define a cor do anel RGB (qualquer cor) e põe o anel em cor fixa.",
            "inputSchema": {
                "type": "object",
                "properties": { "color": { "type": "string", "description": "RRGGBB, ex.: ff0000" } },
                "required": ["color"]
            }
        },
        {
            "name": "set_light_mode",
            "description": "Modo da luz: cool, warm, balanced (brancos), ambient (cor fixa) ou rainbow (arco-íris).",
            "inputSchema": {
                "type": "object",
                "properties": { "mode": { "type": "string", "enum": ["cool", "warm", "balanced", "ambient", "rainbow"] } },
                "required": ["mode"]
            }
        },
        {
            "name": "set_light_brightness",
            "description": "Brilho da luz em % (0-100) da faixa do modo atual.",
            "inputSchema": {
                "type": "object",
                "properties": { "percent": { "type": "integer", "minimum": 0, "maximum": 100 } },
                "required": ["percent"]
            }
        },
        {
            "name": "list_image_controls",
            "description": "Lista os controles de imagem (UVC): chave, tipo, faixa, padrão, valor atual e se está inativo por causa de um modo automático.",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "set_image_control",
            "description": "Altera um controle de imagem pela chave de list_image_controls (ex.: zoom_absolute, focus_automatic_continuous). Para ajustar um manual inativo, desligue antes o automático correspondente.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "control": { "type": "string" },
                    "value": { "type": "integer" }
                },
                "required": ["control", "value"]
            }
        },
        {
            "name": "list_microphones",
            "description": "Lista os microfones USB conectados (o da câmera S600L, Yeti Nano e outros): placa, nome, vid:pid e modelo.",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "get_mic_status",
            "description": "Lê um microfone: ganho em dB e faixa, se está mudo (on=false), fone (se houver), se é a entrada padrão do sistema e quais programas estão gravando dele (in_use_by).",
            "inputSchema": { "type": "object", "properties": { "device": { "type": "string", "description": "Qual microfone (de list_microphones): placa, apelido s600l/nano, vid:pid ou trecho do nome. Sem ele: a entrada padrão do sistema." } } }
        },
        {
            "name": "set_mic_gain",
            "description": "Ganho do microfone em dB, dentro da faixa de get_mic_status (S600L 0-20, Yeti Nano 0-33). Devolve o estado depois da mudança.",
            "inputSchema": {
                "type": "object",
                "properties": { "db": { "type": "number" }, "device": { "type": "string", "description": "Qual microfone (de list_microphones): placa, apelido s600l/nano, vid:pid ou trecho do nome. Sem ele: a entrada padrão do sistema." } },
                "required": ["db"]
            }
        },
        {
            "name": "set_mic_mute",
            "description": "Silencia (muted=true) ou liga (muted=false) o microfone. O botão de mudo físico do Yeti Nano não passa por aqui.",
            "inputSchema": {
                "type": "object",
                "properties": { "muted": { "type": "boolean" }, "device": { "type": "string", "description": "Qual microfone (de list_microphones): placa, apelido s600l/nano, vid:pid ou trecho do nome. Sem ele: a entrada padrão do sistema." } },
                "required": ["muted"]
            }
        },
        {
            "name": "set_mic_default",
            "description": "Torna o microfone a entrada de áudio padrão do sistema (PipeWire).",
            "inputSchema": { "type": "object", "properties": { "device": { "type": "string", "description": "Qual microfone (de list_microphones): placa, apelido s600l/nano, vid:pid ou trecho do nome. Sem ele: a entrada padrão do sistema." } } }
        },
        {
            "name": "set_clean_mic",
            "description": "Microfone limpo: cria (enabled=true) uma entrada nova '<microfone> (limpo)' com redução de ruído, corte de grave e cancelamento de eco do WebRTC por cima do microfone, ou desliga (enabled=false). make_default=true já a torna a entrada padrão. Só um microfone limpo por vez; ligar em outro microfone troca.",
            "inputSchema": {
                "type": "object",
                "properties": { "enabled": { "type": "boolean" }, "make_default": { "type": "boolean" }, "device": { "type": "string", "description": "Qual microfone (de list_microphones): placa, apelido s600l/nano, vid:pid ou trecho do nome. Sem ele: a entrada padrão do sistema." } },
                "required": ["enabled"]
            }
        },
        {
            "name": "set_headphones",
            "description": "Fone ligado ao microfone (ex.: Yeti Nano): volume em dB e/ou mudo. Só para microfones com saída de fone.",
            "inputSchema": {
                "type": "object",
                "properties": { "db": { "type": "number" }, "muted": { "type": "boolean" }, "device": { "type": "string", "description": "Qual microfone (de list_microphones): placa, apelido s600l/nano, vid:pid ou trecho do nome. Sem ele: a entrada padrão do sistema." } }
            }
        },
        {
            "name": "start_recording",
            "description": "Começa a gravar num arquivo (ffmpeg). Formatos de vídeo (câmera + som): mp4 (padrão), mkv, webm. Só áudio: wav, flac, mp3, opus, m4a. Com a câmera virtual ligada, grava de uma saída livre dela sem tirar a câmera dos outros apps. Uma gravação por vez; pare com stop_recording.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "format": { "type": "string", "enum": ["mp4", "mkv", "webm", "wav", "flac", "mp3", "opus", "m4a"] },
                    "mic": { "type": "string", "description": "De onde vem o som: 'padrao' (entrada padrão, o normal), 'limpo' (microfone limpo), 'nenhum' (vídeo mudo) ou um microfone de list_microphones (placa, s600l, nano...)." },
                    "seconds": { "type": "integer", "minimum": 1, "description": "Para sozinha depois de N segundos." },
                    "output": { "type": "string", "description": "Caminho do arquivo. Sem ele: pasta de vídeos ou de música do usuário, com data e hora no nome." }
                }
            }
        },
        {
            "name": "list_screen_targets",
            "description": "O que dá para gravar da tela com start_pc_recording: monitores, áreas de trabalho (qual está à vista) e janelas (id, título, programa, área).",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "start_pc_recording",
            "description": "Começa a gravar o PC: o som que sai do computador (chamada, vídeo) e o microfone, cada um na sua trilha, num MKA; com video=true grava também a tela (X11) num MKV, pela GPU (NVENC) quando dá: inteira, ou só o que vier em windows, workspaces e monitors (list_screen_targets), lado a lado se for mais de um. Janela coberta e área de trabalho fora de vista são gravadas do mesmo jeito. Uma gravação por vez; pare com stop_recording e transcreva com transcribe_recording.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "video": { "type": "boolean", "description": "Grava também a tela. Padrão: false (só áudio), ou true se vier algum alvo." },
                    "windows": { "type": "array", "items": { "type": "string" }, "description": "Janelas: id ou trecho do título ou do programa." },
                    "workspaces": { "type": "array", "items": { "type": "string" }, "description": "Áreas de trabalho: número (a primeira é 1), nome ou 'atual'; '2@DP-1' pega só um monitor dela." },
                    "monitors": { "type": "array", "items": { "type": "string" }, "description": "Monitores, pelo nome da saída." },
                    "system": { "type": "boolean", "description": "Grava o som do sistema. Padrão: true." },
                    "mic": { "type": "string", "description": "Microfone: 'todos' (cada microfone USB na sua trilha; é o padrão), 'padrao' (a entrada padrão), 'limpo', 'nenhum' (só o sistema) ou um microfone de list_microphones." },
                    "fps": { "type": "integer", "minimum": 1, "maximum": 60, "description": "Quadros por segundo da tela. Padrão: 15." },
                    "seconds": { "type": "integer", "minimum": 1, "description": "Para sozinha depois de N segundos." },
                    "output": { "type": "string", "description": "Caminho do arquivo (.mka ou .mkv). Sem ele: pasta de música ou de vídeos, pc-<data e hora>." }
                }
            }
        },
        {
            "name": "transcribe_recording",
            "description": "Transcreve uma gravação com o Whisper, localmente (GPU quando tem). Cada trilha é transcrita sozinha e os trechos saem intercalados pelo tempo com o nome da trilha (Microfone, Sistema), num .txt e num .srt ao lado do arquivo. Demora: cerca de 1 min por 10 min de áudio na GPU.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Arquivo gravado (o path de stop_recording)." },
                    "model": { "type": "string", "description": "Modelo do Whisper. Padrão: large-v3." },
                    "language": { "type": "string", "description": "Idioma da fala (pt, en...). Sem ele: detecta por trilha." }
                },
                "required": ["path"]
            }
        },
        {
            "name": "set_recording_mute",
            "description": "Emudece ou religa uma fonte de som da gravação do PC em andamento, sem parar. Vale só para a gravação: o microfone segue ligado para os outros programas.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "track": { "type": "string", "description": "Trecho do título da trilha: 's600l' (câmera), 'yeti', 'sistema'." },
                    "muted": { "type": "boolean", "description": "true emudece, false religa." }
                },
                "required": ["track", "muted"]
            }
        },
        {
            "name": "stop_recording",
            "description": "Para a gravação em andamento e devolve o arquivo (path) e o tamanho em bytes.",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "get_recording",
            "description": "Gravação em andamento: arquivo, formato, segundos gravados e fontes; recording=false se não houver.",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "reset_image_controls",
            "description": "Volta todos os controles de imagem ao padrão de fábrica.",
            "inputSchema": { "type": "object", "properties": {} }
        }
    ])
}

type R = Result<Value, String>;

/// A gravação vive enquanto o servidor estiver de pé, entre uma chamada e outra.
static RECORDING: Mutex<Option<Recorder>> = Mutex::new(None);

fn finished_json(path: std::path::PathBuf) -> Value {
    let bytes = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
    json!({ "recording": false, "path": path, "bytes": bytes })
}

fn light() -> Result<Light, String> {
    let p = emeetctl_core::find().map_err(|e| e.to_string())?;
    let h = p.hidraw.ok_or("canal HID da câmera não encontrado")?;
    Light::open(&h).map_err(|e| e.to_string())
}

/// Os alvos da tela pedidos em `monitors`, `workspaces` e `windows`.
fn screen_targets(a: &Value) -> Result<Vec<capture::Target>, String> {
    let list = |k: &str| -> Vec<&str> {
        let v = a.get(k).and_then(Value::as_array);
        v.into_iter().flatten().filter_map(Value::as_str).collect()
    };
    let (m, w, n) = (list("monitors"), list("workspaces"), list("windows"));
    if m.is_empty() && w.is_empty() && n.is_empty() {
        return Ok(vec![]);
    }
    let all = capture::targets().map_err(|e| e.to_string())?;
    m.into_iter()
        .map(|s| all.monitor(s))
        .chain(w.into_iter().map(|s| all.workspace(s)))
        .chain(n.into_iter().map(|s| all.window(s)))
        .collect::<Result<_, _>>()
        .map_err(|e| e.to_string())
}

fn video() -> Result<Video, String> {
    let p = emeetctl_core::find().map_err(|e| e.to_string())?;
    let v = p.video.ok_or("nó de vídeo da câmera não encontrado")?;
    Video::open(&v).map_err(|e| e.to_string())
}

fn mic() -> Result<Mic, String> {
    Mic::open().map_err(|e| e.to_string())
}

/// Microfone do argumento `device`; sem ele, a entrada padrão do sistema.
fn mic_arg(a: &Value) -> Result<Mic, String> {
    Mic::find(a.get("device").and_then(Value::as_str)).map_err(|e| e.to_string())
}

fn str_arg<'a>(a: &'a Value, k: &str) -> Result<&'a str, String> {
    a.get(k)
        .and_then(Value::as_str)
        .ok_or(format!("argumento '{k}' ausente"))
}

fn int_arg(a: &Value, k: &str) -> Result<i64, String> {
    a.get(k)
        .and_then(Value::as_i64)
        .ok_or(format!("argumento '{k}' ausente"))
}

fn call(name: &str, a: &Value) -> R {
    let e = |e: emeetctl_core::Error| e.to_string();
    match name {
        "get_status" => {
            let info = emeetctl_core::find().map_err(e)?.info();
            let light = match light().and_then(|mut l| l.status().map_err(e)) {
                Ok(s) => json!(s),
                Err(m) => json!({ "error": m }),
            };
            let mic = match mic().and_then(|m| m.status().map_err(e)) {
                Ok(s) => json!(s),
                Err(m) => json!({ "error": m }),
            };
            Ok(json!({ "device": info, "light": light, "microphone": mic }))
        }
        "set_light_power" => {
            let t = match str_arg(a, "target")? {
                "fill" => Target::Fill,
                "ambient" => Target::Ambient,
                o => return Err(format!("target inválido: {o}")),
            };
            let on = a
                .get("on")
                .and_then(Value::as_bool)
                .ok_or("argumento 'on' ausente")?;
            light()?.set_power(t, on).map_err(e)?;
            Ok(json!({ "ok": true }))
        }
        "set_light_color" => {
            let rgb = light::parse_hex(str_arg(a, "color")?).map_err(e)?;
            light()?.set_color(rgb).map_err(e)?;
            Ok(json!({ "ok": true, "color": light::hex(rgb) }))
        }
        "set_light_mode" => {
            let m = str_arg(a, "mode")?;
            let mode = Mode::parse(m).ok_or(format!("modo inválido: {m}"))?;
            light()?.set_mode(mode).map_err(e)?;
            Ok(json!({ "ok": true, "mode": mode }))
        }
        "set_light_brightness" => {
            let p = int_arg(a, "percent")?.clamp(0, 100) as u8;
            let (mode, raw) = light()?.set_brightness_percent(p).map_err(e)?;
            Ok(
                json!({ "ok": true, "mode": mode, "raw": raw, "percent": light::raw_to_percent(mode, raw) }),
            )
        }
        "list_image_controls" => Ok(json!(video()?.controls().map_err(e)?)),
        "set_image_control" => {
            let v = video()?;
            let c = v.find(str_arg(a, "control")?).map_err(e)?;
            let value = int_arg(a, "value")? as i32;
            if let ControlKind::Menu { items } = &c.kind {
                if !items.iter().any(|(i, _)| *i == value) {
                    return Err(format!("valor {value} fora do menu {items:?}"));
                }
            }
            v.set(c.id, value).map_err(e)?;
            Ok(json!({ "ok": true, "control": c.key, "value": v.get(c.id).map_err(e)? }))
        }
        "set_clean_mic" => {
            use emeetctl_core::mic::{self, clean};
            let on = a
                .get("enabled")
                .and_then(Value::as_bool)
                .ok_or("argumento 'enabled' ausente")?;
            if on {
                let d = mic::find(a.get("device").and_then(Value::as_str)).map_err(e)?;
                clean::enable(&d).map_err(e)?;
                if a.get("make_default").and_then(Value::as_bool) == Some(true) {
                    clean::make_default().map_err(e)?;
                }
            } else {
                clean::disable().map_err(e)?;
            }
            Ok(json!(clean::status()))
        }
        "list_microphones" => Ok(json!(emeetctl_core::mic::list())),
        "get_mic_status" => Ok(json!(mic_arg(a)?.status().map_err(e)?)),
        "set_headphones" => {
            let m = mic_arg(a)?;
            if let Some(db) = a.get("db").and_then(Value::as_f64) {
                m.set_headphones(db as f32).map_err(e)?;
            }
            if let Some(muted) = a.get("muted").and_then(Value::as_bool) {
                m.set_headphones_on(!muted).map_err(e)?;
            }
            Ok(json!(m.status().map_err(e)?))
        }
        "set_mic_gain" => {
            let db = a
                .get("db")
                .and_then(Value::as_f64)
                .ok_or("argumento 'db' ausente")?;
            let m = mic_arg(a)?;
            m.set_gain(db as f32).map_err(e)?;
            Ok(json!(m.status().map_err(e)?))
        }
        "set_mic_mute" => {
            let muted = a
                .get("muted")
                .and_then(Value::as_bool)
                .ok_or("argumento 'muted' ausente")?;
            let m = mic_arg(a)?;
            m.set_on(!muted).map_err(e)?;
            Ok(json!(m.status().map_err(e)?))
        }
        "set_mic_default" => {
            let m = mic_arg(a)?;
            m.make_default().map_err(e)?;
            Ok(json!(m.status().map_err(e)?))
        }
        "start_recording" => {
            let mut rec = RECORDING.lock().unwrap();
            if let Some(r) = rec.as_mut() {
                if r.finished().is_none() {
                    return Err(format!("já está gravando em {}", r.path().display()));
                }
            }
            let format = a.get("format").and_then(Value::as_str).unwrap_or("mp4");
            let mut o = Options::new(format.parse().map_err(e)?);
            o.audio = Audio::parse(a.get("mic").and_then(Value::as_str)).map_err(e)?;
            o.seconds = a.get("seconds").and_then(Value::as_u64).map(|s| s as u32);
            o.output = a.get("output").and_then(Value::as_str).map(Into::into);
            let r = Recorder::start(&o).map_err(e)?;
            let mut st = json!(r.status());
            st["recording"] = json!(true);
            *rec = Some(r);
            Ok(st)
        }
        "list_screen_targets" => Ok(json!(capture::targets().map_err(e)?)),
        "start_pc_recording" => {
            let mut rec = RECORDING.lock().unwrap();
            if let Some(r) = rec.as_mut() {
                if r.finished().is_none() {
                    return Err(format!("já está gravando em {}", r.path().display()));
                }
            }
            let flag = |k: &str, d: bool| a.get(k).and_then(Value::as_bool).unwrap_or(d);
            let targets = screen_targets(a)?;
            let mut o = PcOptions {
                video: flag("video", !targets.is_empty()),
                targets,
                system: flag("system", true),
                mic: match a.get("mic").and_then(Value::as_str) {
                    Some(m) => Audio::parse(Some(m)).map_err(e)?,
                    None => Audio::every_or_default(),
                },
                ..PcOptions::default()
            };
            if let Some(f) = a.get("fps").and_then(Value::as_u64) {
                o.fps = f.clamp(1, 60) as u32;
            }
            o.seconds = a.get("seconds").and_then(Value::as_u64).map(|s| s as u32);
            o.output = a.get("output").and_then(Value::as_str).map(Into::into);
            let r = Recorder::start_pc(&o).map_err(e)?;
            let mut st = json!(r.status());
            st["recording"] = json!(true);
            *rec = Some(r);
            Ok(st)
        }
        "transcribe_recording" => {
            let path = a
                .get("path")
                .and_then(Value::as_str)
                .ok_or("argumento 'path' ausente")?;
            let mut o = emeetctl_core::transcribe::Options::default();
            if let Some(m) = a.get("model").and_then(Value::as_str) {
                o.model = m.into();
            }
            o.language = a.get("language").and_then(Value::as_str).map(Into::into);
            let t = emeetctl_core::transcribe::transcribe(path.as_ref(), &o).map_err(e)?;
            Ok(json!(t))
        }
        "set_recording_mute" => {
            let mut rec = RECORDING.lock().unwrap();
            let r = rec.as_mut().ok_or("nenhuma gravação em andamento")?;
            let piece = a.get("track").and_then(Value::as_str);
            let piece = piece.ok_or("argumento 'track' ausente")?;
            let muted = a.get("muted").and_then(Value::as_bool);
            let muted = muted.ok_or("argumento 'muted' ausente")?;
            let titles = r.tracks().iter().map(|(t, _)| t.clone()).collect();
            let title = record::find_track(titles, piece).map_err(e)?;
            r.set_muted(&title, muted).map_err(e)?;
            Ok(json!({ "track": title, "muted": muted }))
        }
        "stop_recording" => {
            let r = RECORDING
                .lock()
                .unwrap()
                .take()
                .ok_or("nenhuma gravação em andamento")?;
            Ok(finished_json(r.stop().map_err(e)?))
        }
        "get_recording" => {
            let mut rec = RECORDING.lock().unwrap();
            let Some(r) = rec.as_mut() else {
                return Ok(json!({ "recording": false }));
            };
            match r.finished() {
                None => {
                    let mut st = json!(r.status());
                    st["recording"] = json!(true);
                    Ok(st)
                }
                // terminou sozinha (fim do tempo ou erro)
                Some(done) => {
                    rec.take();
                    Ok(finished_json(done.map_err(e)?))
                }
            }
        }
        "reset_image_controls" => {
            Ok(json!({ "ok": true, "reset": video()?.reset_defaults().map_err(e)? }))
        }
        _ => Err(format!("ferramenta desconhecida: {name}")),
    }
}

fn handle(msg: &Value) -> Option<Value> {
    let id = msg.get("id")?.clone(); // notificação: sem resposta
    let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
    let params = msg.get("params").cloned().unwrap_or(Value::Null);
    let result = match method {
        "initialize" => {
            let version = params
                .get("protocolVersion")
                .and_then(Value::as_str)
                .unwrap_or(PROTOCOL_VERSION);
            json!({
                "protocolVersion": version,
                "capabilities": { "tools": {} },
                "serverInfo": { "name": "emeetctl", "version": env!("CARGO_PKG_VERSION") },
                "instructions": "Controla a webcam EMEET SmartCam S600L: luz (anel RGB e fill light), imagem (foco, zoom, exposição, balanço de branco), microfones USB, o da câmera e outros como o Yeti Nano (ganho, mudo, fone, entrada padrão), e grava vídeo ou só áudio em arquivo. Use get_status antes de mudar algo."
            })
        }
        "ping" => json!({}),
        "tools/list" => json!({ "tools": tools() }),
        "tools/call" => {
            let name = params.get("name").and_then(Value::as_str).unwrap_or("");
            let args = params.get("arguments").cloned().unwrap_or(json!({}));
            match call(name, &args) {
                Ok(v) => {
                    json!({ "content": [{ "type": "text", "text": serde_json::to_string_pretty(&v).unwrap() }] })
                }
                Err(m) => json!({ "content": [{ "type": "text", "text": m }], "isError": true }),
            }
        }
        _ => {
            return Some(json!({ "jsonrpc": "2.0", "id": id,
                "error": { "code": -32601, "message": format!("método não suportado: {method}") } }))
        }
    };
    Some(json!({ "jsonrpc": "2.0", "id": id, "result": result }))
}

fn main() {
    let stdin = std::io::stdin();
    let mut out = std::io::stdout().lock();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let reply = match serde_json::from_str::<Value>(&line) {
            Ok(msg) => handle(&msg),
            Err(e) => Some(json!({ "jsonrpc": "2.0", "id": null,
                "error": { "code": -32700, "message": e.to_string() } })),
        };
        if let Some(r) = reply {
            let _ = writeln!(out, "{r}");
            let _ = out.flush();
        }
    }
}
