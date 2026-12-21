// Scripts del cliente en este servidor: viven solo aquí, en la
// carpeta de scripts junto a los datos del agente. Cada script se
// guarda como fichero (<id>.ps1 en Windows, <id>.sh en Linux) con su
// checksum SHA-256 verificado al subirlo, y un scripts.json los
// describe (nombre, descripción, sistema, checksum, programación y
// datos de la última ejecución). La salida de la última ejecución se
// guarda en <id>_exec_<timestamp>.txt; una nueva borra la anterior.
// La salida es texto y solo texto: el centro la muestra escapada.
//
// Tasks: subir_script (crear y modificar son el mismo upsert),
// borrar_script, listar_scripts, ejecutar_script, matar_script y
// ver_salida_script. La ejecución programada (cada ciclo o cada X
// segundos; la programación es por servidor y la manda el centro)
// la revisa el bucle principal en cada ciclo de 10 s, sin
// tasks del centro. Un script en marcha no bloquea la monitorización:
// corre en su propia tarea y solo puede haber una ejecución por script.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

pub const TAMANO_MAXIMO: usize = 1024 * 1024; // 1 MB de texto
const SALIDA_MAXIMA: usize = 1024 * 1024; // tope de salida guardada

/// Cuándo corre un script en este servidor: manual, en cada ciclo
/// (10 s) o cada X segundos. Al deserializar acepta el formato
/// antiguo {tipo, minutos} (minutos x 60 si no hay segundos); al
/// serializar manda segundos y también minutos (ceil) por si quien
/// lo lee es un centro anterior.
#[derive(Clone)]
pub struct Programacion {
    /// "manual" | "ciclo" | "intervalo"
    pub tipo: String,
    pub segundos: i64,
}

fn programacion_manual() -> String { "manual".into() }

impl Default for Programacion {
    fn default() -> Self {
        Programacion { tipo: programacion_manual(), segundos: 300 }
    }
}

impl Programacion {
    /// Tipo válido y segundos con tope (10 s .. 30 días).
    fn saneada(&self) -> Self {
        Programacion {
            tipo: match self.tipo.as_str() {
                "ciclo" => "ciclo".into(),
                "intervalo" => "intervalo".into(),
                _ => "manual".into(),
            },
            segundos: self.segundos.clamp(10, 2_592_000),
        }
    }
}

impl<'de> Deserialize<'de> for Programacion {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where D: serde::Deserializer<'de> {
        #[derive(Deserialize)]
        struct Cruda {
            #[serde(default = "programacion_manual")]
            tipo: String,
            #[serde(default)]
            segundos: Option<i64>,
            #[serde(default)]
            minutos: Option<i64>,
        }
        let cruda = Cruda::deserialize(deserializer)?;
        Ok(Programacion {
            tipo: cruda.tipo,
            segundos: cruda.segundos
                .or_else(|| cruda.minutos.map(|m| m.saturating_mul(60)))
                .unwrap_or(300),
        })
    }
}

impl Serialize for Programacion {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where S: serde::Serializer {
        use serde::ser::SerializeMap;
        let mut mapa = serializer.serialize_map(Some(3))?;
        mapa.serialize_entry("tipo", &self.tipo)?;
        mapa.serialize_entry("segundos", &self.segundos)?;
        mapa.serialize_entry("minutos", &((self.segundos + 59) / 60))?;
        mapa.end()
    }
}

#[derive(Serialize, Deserialize, Clone, Default)]
pub struct UltimaEjecucion {
    pub fecha: String,
    #[serde(default)]
    pub fin: Option<String>,
    /// "en_curso" | "ok" | "error" | "timeout" | "matada"
    pub estado: String,
    #[serde(default)]
    pub codigo: Option<i32>,
    #[serde(default)]
    pub duracion_ms: Option<u64>,
    #[serde(default)]
    pub fichero_salida: Option<String>,
    #[serde(default)]
    pub truncada: bool,
    /// "manual" | "programada"
    #[serde(default)]
    pub origen: String,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct ScriptLocal {
    pub id: String,
    pub nombre: String,
    #[serde(default)]
    pub descripcion: String,
    /// "windows" | "linux": la versión subida a este servidor.
    pub sistema: String,
    pub checksum: String,
    pub tamano: usize,
    #[serde(default = "tiempo_defecto")]
    pub tiempo_max_seg: u64,
    #[serde(default)]
    pub programacion: Programacion,
    #[serde(default)]
    pub proxima_ejecucion: Option<String>,
    #[serde(default)]
    pub ultima_ejecucion: Option<UltimaEjecucion>,
    #[serde(default)]
    pub actualizado_en: String,
}

fn tiempo_defecto() -> u64 { 60 }

#[derive(Serialize, Deserialize, Default)]
struct Descriptor {
    #[serde(default)]
    scripts: Vec<ScriptLocal>,
}

/// Ejecuciones en marcha: id -> señal de matar. Solo una por script.
struct EnCurso {
    matar: Arc<AtomicBool>,
    aviso: Arc<tokio::sync::Notify>,
}

fn en_curso() -> &'static Mutex<HashMap<String, EnCurso>> {
    static MAPA: OnceLock<Mutex<HashMap<String, EnCurso>>> = OnceLock::new();
    MAPA.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Cerrojo del descriptor: subir/borrar/ejecutar lo tocan desde
/// tareas distintas y el JSON no debe quedar a medias.
fn cerrojo() -> &'static Mutex<()> {
    static CERROJO: OnceLock<Mutex<()>> = OnceLock::new();
    CERROJO.get_or_init(|| Mutex::new(()))
}

pub fn carpeta_scripts() -> PathBuf {
    crate::carpeta_datos().join("scripts")
}

fn sistema_actual() -> &'static str {
    if cfg!(windows) { "windows" } else { "linux" }
}

fn extension(sistema: &str) -> &'static str {
    if sistema == "windows" { "ps1" } else { "sh" }
}

fn id_valido(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64
        && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

fn ruta_descriptor(carpeta: &Path) -> PathBuf { carpeta.join("scripts.json") }

fn leer_descriptor(carpeta: &Path) -> Descriptor {
    std::fs::read_to_string(ruta_descriptor(carpeta))
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default()
}

fn guardar_descriptor(carpeta: &Path, descriptor: &Descriptor) -> Result<(), String> {
    std::fs::create_dir_all(carpeta)
        .map_err(|e| format!("no se pudo crear la carpeta de scripts: {e}"))?;
    proteger(carpeta, true);
    let temporal = carpeta.join("scripts.json.tmp");
    let texto = serde_json::to_string_pretty(descriptor)
        .map_err(|e| format!("no se pudo serializar el descriptor: {e}"))?;
    std::fs::write(&temporal, texto)
        .map_err(|e| format!("no se pudo guardar el descriptor: {e}"))?;
    proteger(&temporal, false);
    std::fs::rename(&temporal, ruta_descriptor(carpeta))
        .map_err(|e| format!("no se pudo guardar el descriptor: {e}"))
}

/// Carpeta y ficheros solo para el usuario del agente (root/SYSTEM).
fn proteger(ruta: &Path, es_carpeta: bool) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let modo = if es_carpeta { 0o700 } else { 0o600 };
        let _ = std::fs::set_permissions(ruta, std::fs::Permissions::from_mode(modo));
    }
    #[cfg(not(unix))]
    let _ = (ruta, es_carpeta);
}

pub fn checksum_sha256(contenido: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(contenido);
    hasher.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

fn texto(comando: &serde_json::Value, clave: &str) -> String {
    comando.get(clave).and_then(|v| v.as_str()).unwrap_or("").to_string()
}

/// Subir (o modificar) un script: verifica tamaño y checksum antes de
/// tocar nada; si el checksum no coincide se rechaza entero.
pub fn subir(comando: &serde_json::Value) -> serde_json::Value {
    subir_en(&carpeta_scripts(), comando)
}

fn subir_en(carpeta: &Path, comando: &serde_json::Value) -> serde_json::Value {
    let id = texto(comando, "script_id");
    let nombre = texto(comando, "nombre");
    let descripcion = texto(comando, "descripcion");
    let sistema = texto(comando, "sistema");
    let contenido = texto(comando, "contenido");
    let checksum = texto(comando, "checksum").to_lowercase();
    if !id_valido(&id) {
        return error("id de script no válido");
    }
    if nombre.trim().is_empty() || nombre.chars().count() > 120 {
        return error("nombre de script no válido");
    }
    if sistema != sistema_actual() {
        return error("la versión del script no es para el sistema de este servidor");
    }
    if contenido.len() > TAMANO_MAXIMO {
        return error("el script supera el tamaño máximo de 1 MB");
    }
    if checksum_sha256(contenido.as_bytes()) != checksum {
        return error("el checksum no coincide: la subida llegó incompleta o alterada");
    }
    let tiempo_max_seg = comando.get("tiempo_max_seg")
        .and_then(|v| v.as_u64()).unwrap_or(60).clamp(1, 86_400);
    let programacion: Programacion = comando.get("programacion")
        .cloned()
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default();
    let programacion = programacion.saneada();

    let _guardia = cerrojo().lock().unwrap();
    if let Err(e) = std::fs::create_dir_all(carpeta) {
        return error(&format!("no se pudo crear la carpeta de scripts: {e}"));
    }
    proteger(carpeta, true);
    // Escritura atómica: temporal y renombrado, nunca a medias.
    let destino = carpeta.join(format!("{id}.{}", extension(&sistema)));
    let temporal = carpeta.join(format!("{id}.tmp"));
    if let Err(e) = std::fs::write(&temporal, contenido.as_bytes()) {
        return error(&format!("no se pudo guardar el script: {e}"));
    }
    proteger(&temporal, false);
    if let Err(e) = std::fs::rename(&temporal, &destino) {
        return error(&format!("no se pudo guardar el script: {e}"));
    }
    // Si antes había la otra extensión, fuera.
    let otra = if sistema == "windows" { "sh" } else { "ps1" };
    let _ = std::fs::remove_file(carpeta.join(format!("{id}.{otra}")));

    let mut descriptor = leer_descriptor(carpeta);
    let anterior = descriptor.scripts.iter().find(|s| s.id == id).cloned();
    let proxima = if programacion.tipo == "intervalo" {
        Some((chrono::Utc::now()
            + chrono::Duration::seconds(programacion.segundos)).to_rfc3339())
    } else {
        None
    };
    let entrada = ScriptLocal {
        id: id.clone(),
        nombre: nombre.trim().to_string(),
        descripcion: descripcion.chars().take(500).collect(),
        sistema,
        checksum,
        tamano: contenido.len(),
        tiempo_max_seg,
        programacion,
        proxima_ejecucion: proxima,
        ultima_ejecucion: anterior.and_then(|a| a.ultima_ejecucion),
        actualizado_en: chrono::Utc::now().to_rfc3339(),
    };
    descriptor.scripts.retain(|s| s.id != id);
    descriptor.scripts.push(entrada);
    descriptor.scripts.sort_by(|a, b| a.nombre.cmp(&b.nombre));
    match guardar_descriptor(carpeta, &descriptor) {
        Ok(()) => serde_json::json!({"ok": true, "script_id": id}),
        Err(e) => error(&e),
    }
}

pub fn borrar(comando: &serde_json::Value) -> serde_json::Value {
    borrar_en(&carpeta_scripts(), &texto(comando, "script_id"))
}

fn borrar_en(carpeta: &Path, id: &str) -> serde_json::Value {
    if !id_valido(id) {
        return error("id de script no válido");
    }
    // Si está en marcha, se mata antes de borrarlo.
    matar_en(id);
    let _guardia = cerrojo().lock().unwrap();
    let mut descriptor = leer_descriptor(carpeta);
    let existia = descriptor.scripts.iter().any(|s| s.id == id);
    descriptor.scripts.retain(|s| s.id != id);
    for ext in ["ps1", "sh", "tmp"] {
        let _ = std::fs::remove_file(carpeta.join(format!("{id}.{ext}")));
    }
    borrar_salidas(carpeta, id);
    match guardar_descriptor(carpeta, &descriptor) {
        Ok(()) => serde_json::json!({"ok": true, "script_id": id, "existia": existia}),
        Err(e) => error(&e),
    }
}

fn borrar_salidas(carpeta: &Path, id: &str) {
    let prefijo = format!("{id}_exec_");
    if let Ok(entradas) = std::fs::read_dir(carpeta) {
        for entrada in entradas.flatten() {
            if entrada.file_name().to_string_lossy().starts_with(&prefijo) {
                let _ = std::fs::remove_file(entrada.path());
            }
        }
    }
}

pub fn listar() -> serde_json::Value {
    listar_en(&carpeta_scripts())
}

fn listar_en(carpeta: &Path) -> serde_json::Value {
    let descriptor = leer_descriptor(carpeta);
    let corriendo = en_curso().lock().unwrap();
    let scripts: Vec<serde_json::Value> = descriptor.scripts.iter().map(|s| {
        let mut valor = serde_json::to_value(s).unwrap_or_else(|_| serde_json::json!({}));
        valor["en_curso"] = serde_json::json!(corriendo.contains_key(&s.id));
        valor
    }).collect();
    serde_json::json!({"ok": true, "scripts": scripts})
}

pub fn ver_salida(comando: &serde_json::Value) -> serde_json::Value {
    ver_salida_en(&carpeta_scripts(), &texto(comando, "script_id"))
}

fn ver_salida_en(carpeta: &Path, id: &str) -> serde_json::Value {
    if !id_valido(id) {
        return error("id de script no válido");
    }
    let descriptor = leer_descriptor(carpeta);
    let Some(script) = descriptor.scripts.iter().find(|s| s.id == id) else {
        return error("el script no está en este servidor");
    };
    let ultima = script.ultima_ejecucion.clone();
    let salida = ultima.as_ref()
        .and_then(|u| u.fichero_salida.clone())
        .and_then(|fichero| {
            // Solo el nombre, nunca una ruta que salga de la carpeta.
            let nombre = Path::new(&fichero).file_name()?.to_string_lossy().to_string();
            std::fs::read(carpeta.join(nombre)).ok()
        })
        .map(|bytes| String::from_utf8_lossy(
            &bytes[..bytes.len().min(SALIDA_MAXIMA)]).to_string())
        .unwrap_or_default();
    serde_json::json!({
        "ok": true, "script_id": id, "nombre": script.nombre,
        "salida": salida, "ultima_ejecucion": ultima,
        "en_curso": en_curso().lock().unwrap().contains_key(id),
    })
}

/// Arranca la ejecución en segundo plano y responde enseguida: el
/// tiempo máximo lo pone el usuario y puede ser largo, así que el
/// resultado se consulta en la lista / última ejecución.
pub fn ejecutar(comando: &serde_json::Value) -> serde_json::Value {
    ejecutar_en(&carpeta_scripts(), &texto(comando, "script_id"), "manual")
}

fn ejecutar_en(carpeta: &Path, id: &str, origen: &str) -> serde_json::Value {
    if !id_valido(id) {
        return error("id de script no válido");
    }
    let descriptor = leer_descriptor(carpeta);
    let Some(script) = descriptor.scripts.iter().find(|s| s.id == id).cloned() else {
        return error("el script no está en este servidor");
    };
    let ruta = carpeta.join(format!("{id}.{}", extension(&script.sistema)));
    if !ruta.exists() {
        return error("el fichero del script no está en este servidor");
    }
    let senal = EnCurso {
        matar: Arc::new(AtomicBool::new(false)),
        aviso: Arc::new(tokio::sync::Notify::new()),
    };
    {
        let mut mapa = en_curso().lock().unwrap();
        if mapa.contains_key(id) {
            return error("el script ya se está ejecutando");
        }
        mapa.insert(id.to_string(), EnCurso {
            matar: senal.matar.clone(), aviso: senal.aviso.clone(),
        });
    }
    let carpeta = carpeta.to_path_buf();
    let origen = origen.to_string();
    tokio::spawn(async move {
        ejecutar_interno(&carpeta, &script, &ruta, &origen, senal).await;
    });
    serde_json::json!({"ok": true, "script_id": id, "en_curso": true})
}

pub fn matar(comando: &serde_json::Value) -> serde_json::Value {
    matar_en(&texto(comando, "script_id"))
}

fn matar_en(id: &str) -> serde_json::Value {
    if !id_valido(id) {
        return error("id de script no válido");
    }
    let mapa = en_curso().lock().unwrap();
    match mapa.get(id) {
        Some(senal) => {
            senal.matar.store(true, Ordering::SeqCst);
            senal.aviso.notify_waiters();
            serde_json::json!({"ok": true, "script_id": id})
        }
        None => error("el script no se está ejecutando"),
    }
}

/// Revisión de programados en cada ciclo de monitorización (10 s):
/// "ciclo" corre en cada ciclo si no está ya en marcha; "intervalo"
/// cuando llega su hora, y se reprograma desde ahora.
pub fn revisar_programados() {
    let carpeta = carpeta_scripts();
    let ahora = chrono::Utc::now();
    let debidos: Vec<String> = {
        let _guardia = cerrojo().lock().unwrap();
        let mut descriptor = leer_descriptor(&carpeta);
        let mut debidos = Vec::new();
        let mut cambiado = false;
        for script in descriptor.scripts.iter_mut() {
            match script.programacion.tipo.as_str() {
                "ciclo" => debidos.push(script.id.clone()),
                "intervalo" => {
                    let toca = script.proxima_ejecucion.as_deref()
                        .and_then(|f| chrono::DateTime::parse_from_rfc3339(f).ok())
                        .map(|f| f.with_timezone(&chrono::Utc) <= ahora)
                        .unwrap_or(true);
                    if toca {
                        debidos.push(script.id.clone());
                        script.proxima_ejecucion = Some(
                            (ahora + chrono::Duration::seconds(
                                script.programacion.segundos.clamp(10, 2_592_000)))
                                .to_rfc3339());
                        cambiado = true;
                    }
                }
                _ => {}
            }
        }
        if cambiado {
            let _ = guardar_descriptor(&carpeta, &descriptor);
        }
        debidos
    };
    for id in debidos {
        // Si ya está en marcha, ejecutar_en lo rechaza sin ruido.
        let _ = ejecutar_en(&carpeta, &id, "programada");
    }
}

async fn ejecutar_interno(carpeta: &Path, script: &ScriptLocal, ruta: &Path,
                          origen: &str, senal: EnCurso) {
    let inicio = chrono::Utc::now();
    let t0 = std::time::Instant::now();
    actualizar_ultima(carpeta, &script.id, UltimaEjecucion {
        fecha: inicio.to_rfc3339(),
        estado: "en_curso".into(),
        origen: origen.to_string(),
        ..Default::default()
    });

    let mut comando = comando_script(&script.sistema, ruta);
    comando.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    #[cfg(unix)]
    {
        // Grupo propio para poder matar también a sus hijos.
        unsafe {
            comando.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
    }
    let resultado = match comando.spawn() {
        Ok(mut hijo) => {
            let pid = hijo.id();
            let salida_std = hijo.stdout.take().map(leer_con_tope);
            let salida_err = hijo.stderr.take().map(leer_con_tope);
            let espera = hijo.wait();
            tokio::pin!(espera);
            let limite = std::time::Duration::from_secs(script.tiempo_max_seg);
            let mut estado = "ok";
            let codigo = tokio::select! {
                fin = &mut espera => fin.ok().and_then(|s| s.code()),
                _ = tokio::time::sleep(limite) => {
                    estado = "timeout";
                    matar_proceso(pid).await;
                    espera.await.ok().and_then(|s| s.code())
                }
                _ = senal.aviso.notified() => {
                    estado = "matada";
                    matar_proceso(pid).await;
                    espera.await.ok().and_then(|s| s.code())
                }
            };
            if senal.matar.load(Ordering::SeqCst) && estado == "ok" {
                estado = "matada";
            }
            if estado == "ok" && codigo != Some(0) {
                estado = "error";
            }
            let (stdout, truncada_std) = match salida_std {
                Some(tarea) => tarea.await.unwrap_or_default(),
                None => (Vec::new(), false),
            };
            let (stderr, truncada_err) = match salida_err {
                Some(tarea) => tarea.await.unwrap_or_default(),
                None => (Vec::new(), false),
            };
            (estado.to_string(), codigo, stdout, stderr,
             truncada_std || truncada_err)
        }
        Err(e) => ("error".to_string(), None,
                   Vec::new(),
                   format!("No se pudo arrancar el script: {e}").into_bytes(),
                   false),
    };
    let (estado, codigo, stdout, stderr, truncada) = resultado;

    // Solo la última salida: se borran las anteriores y se guarda
    // esta en <id>_exec_<timestamp>.txt, como texto plano.
    let marca = inicio.format("%Y%m%dT%H%M%SZ").to_string();
    let fichero = format!("{}_exec_{marca}.txt", script.id);
    let mut contenido = Vec::new();
    contenido.extend_from_slice(&stdout);
    if !stderr.is_empty() {
        if !contenido.is_empty() && !contenido.ends_with(b"\n") {
            contenido.push(b'\n');
        }
        contenido.extend_from_slice(b"--- errores ---\n");
        contenido.extend_from_slice(&stderr);
    }
    if truncada {
        contenido.extend_from_slice(
            b"\n[Salida recortada: supera el tope de 1 MB guardado.]\n");
    }
    {
        let _guardia = cerrojo().lock().unwrap();
        borrar_salidas(carpeta, &script.id);
        let ruta_salida = carpeta.join(&fichero);
        if std::fs::write(&ruta_salida, &contenido).is_ok() {
            proteger(&ruta_salida, false);
        }
    }
    actualizar_ultima(carpeta, &script.id, UltimaEjecucion {
        fecha: inicio.to_rfc3339(),
        fin: Some(chrono::Utc::now().to_rfc3339()),
        estado,
        codigo,
        duracion_ms: Some(t0.elapsed().as_millis() as u64),
        fichero_salida: Some(fichero),
        truncada,
        origen: origen.to_string(),
    });
    en_curso().lock().unwrap().remove(&script.id);
    println!("Script {} ({}) ejecutado: {} en {} ms.",
             script.nombre, script.id, origen, t0.elapsed().as_millis());
}

fn actualizar_ultima(carpeta: &Path, id: &str, ultima: UltimaEjecucion) {
    let _guardia = cerrojo().lock().unwrap();
    let mut descriptor = leer_descriptor(carpeta);
    if let Some(script) = descriptor.scripts.iter_mut().find(|s| s.id == id) {
        script.ultima_ejecucion = Some(ultima);
        let _ = guardar_descriptor(carpeta, &descriptor);
    }
}

/// Intérprete con argumentos fijos, sin shell intermedia nuestra:
/// el script es el programa; en Linux /bin/sh y en Windows
/// PowerShell con la política de ejecución solo para este proceso.
fn comando_script(sistema: &str, ruta: &Path) -> tokio::process::Command {
    if sistema == "windows" {
        let mut comando = tokio::process::Command::new("powershell.exe");
        comando.args(["-NoProfile", "-NonInteractive",
                      "-ExecutionPolicy", "Bypass", "-File"])
            .arg(ruta);
        comando
    } else {
        let mut comando = tokio::process::Command::new("/bin/sh");
        comando.arg(ruta);
        comando
    }
}

async fn matar_proceso(pid: Option<u32>) {
    #[cfg(unix)]
    if let Some(pid) = pid {
        // Grupo entero (setsid al arrancar): hijos incluidos.
        unsafe { libc::kill(-(pid as i32), libc::SIGKILL); }
    }
    #[cfg(windows)]
    if let Some(pid) = pid {
        let _ = tokio::process::Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status().await;
    }
    // El wait() en curso recoge el cadáver al morir el proceso.
    #[cfg(not(any(unix, windows)))]
    let _ = pid;
}

/// Lee un flujo hasta el tope y sigue drenando sin guardar más, para
/// que el script no se bloquee escribiendo en una tubería llena.
fn leer_con_tope<R>(mut flujo: R)
    -> tokio::task::JoinHandle<(Vec<u8>, bool)>
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        use tokio::io::AsyncReadExt;
        let mut guardado: Vec<u8> = Vec::new();
        let mut truncada = false;
        let mut bufer = [0u8; 8192];
        loop {
            match flujo.read(&mut bufer).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let hueco = SALIDA_MAXIMA.saturating_sub(guardado.len());
                    if n > hueco {
                        truncada = true;
                    }
                    guardado.extend_from_slice(&bufer[..n.min(hueco)]);
                }
            }
        }
        (guardado, truncada)
    })
}

fn error(mensaje: &str) -> serde_json::Value {
    serde_json::json!({"ok": false, "error": mensaje})
}

#[cfg(test)]
mod tests {
    use super::*;

    fn carpeta_temporal(nombre: &str) -> PathBuf {
        let carpeta = std::env::temp_dir().join(format!(
            "farant-scripts-test-{nombre}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&carpeta);
        std::fs::create_dir_all(&carpeta).unwrap();
        carpeta
    }

    fn comando_subida(id: &str, contenido: &str) -> serde_json::Value {
        serde_json::json!({
            "script_id": id, "nombre": "Prueba", "descripcion": "desc",
            "sistema": sistema_actual(), "contenido": contenido,
            "checksum": checksum_sha256(contenido.as_bytes()),
            "tiempo_max_seg": 10,
            "programacion": {"tipo": "manual", "segundos": 300},
        })
    }

    #[test]
    fn programacion_segundos_y_legacy_minutos() {
        // Formato nuevo: segundos.
        let nueva: Programacion = serde_json::from_value(
            serde_json::json!({"tipo": "intervalo", "segundos": 90}))
            .unwrap();
        assert_eq!(nueva.segundos, 90);
        // scripts.json antiguo o centro antiguo: minutos x 60.
        let legacy: Programacion = serde_json::from_value(
            serde_json::json!({"tipo": "intervalo", "minutos": 5}))
            .unwrap();
        assert_eq!(legacy.segundos, 300);
        // Con los dos, mandan los segundos.
        let ambas: Programacion = serde_json::from_value(
            serde_json::json!({"tipo": "intervalo", "segundos": 45,
                               "minutos": 5})).unwrap();
        assert_eq!(ambas.segundos, 45);
        // Sin nada: manual.
        let vacia: Programacion =
            serde_json::from_value(serde_json::json!({})).unwrap();
        assert_eq!(vacia.tipo, "manual");
        // Al serializar van segundos y minutos (ceil).
        let valor = serde_json::to_value(&nueva).unwrap();
        assert_eq!(valor["segundos"], 90);
        assert_eq!(valor["minutos"], 2);
        // Saneada: tipo desconocido a manual, segundos con tope.
        let rara = Programacion { tipo: "cuando_sea".into(), segundos: 1 }
            .saneada();
        assert_eq!(rara.tipo, "manual");
        assert_eq!(rara.segundos, 10);
    }

    #[test]
    fn subir_con_intervalo_en_segundos_programa_la_proxima() {
        let carpeta = carpeta_temporal("intervalo");
        let id = "55555555-5555-5555-5555-555555555555";
        let mut comando = comando_subida(id, "echo hola");
        comando["programacion"] =
            serde_json::json!({"tipo": "intervalo", "segundos": 90});
        assert_eq!(subir_en(&carpeta, &comando)["ok"], true);
        let lista = listar_en(&carpeta);
        assert_eq!(lista["scripts"][0]["programacion"]["segundos"], 90);
        let proxima = lista["scripts"][0]["proxima_ejecucion"]
            .as_str().expect("con intervalo hay próxima ejecución");
        let cuando = chrono::DateTime::parse_from_rfc3339(proxima).unwrap();
        let faltan = (cuando.with_timezone(&chrono::Utc)
            - chrono::Utc::now()).num_seconds();
        assert!((80..=90).contains(&faltan), "faltan {faltan} s");
    }

    #[test]
    fn checksum_malo_se_rechaza_y_no_guarda_nada() {
        let carpeta = carpeta_temporal("checksum");
        let mut comando = comando_subida("11111111-1111-1111-1111-111111111111", "echo hola");
        comando["checksum"] = serde_json::json!("0".repeat(64));
        let resultado = subir_en(&carpeta, &comando);
        assert_eq!(resultado["ok"], false);
        assert_eq!(listar_en(&carpeta)["scripts"].as_array().unwrap().len(), 0);
    }

    #[test]
    fn mas_de_un_mb_se_rechaza() {
        let carpeta = carpeta_temporal("tamano");
        let grande = "x".repeat(TAMANO_MAXIMO + 1);
        let resultado = subir_en(&carpeta,
            &comando_subida("22222222-2222-2222-2222-222222222222", &grande));
        assert_eq!(resultado["ok"], false);
    }

    #[tokio::test]
    async fn subir_ejecutar_salida_y_borrar() {
        let carpeta = carpeta_temporal("ciclo");
        let id = "33333333-3333-3333-3333-333333333333";
        let contenido = if cfg!(windows) { "Write-Output hola" } else { "echo hola" };
        assert_eq!(subir_en(&carpeta, &comando_subida(id, contenido))["ok"], true);
        let lista = listar_en(&carpeta);
        assert_eq!(lista["scripts"][0]["nombre"], "Prueba");
        assert_eq!(ejecutar_en(&carpeta, id, "manual")["ok"], true);
        // Espera a que termine (respuesta inmediata, fondo asíncrono).
        for _ in 0..100 {
            if !en_curso().lock().unwrap().contains_key(id) { break; }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        let salida = ver_salida_en(&carpeta, id);
        assert_eq!(salida["ok"], true);
        assert!(salida["salida"].as_str().unwrap().contains("hola"));
        assert_eq!(salida["ultima_ejecucion"]["estado"], "ok");
        // Solo queda un fichero de salida.
        let salidas = std::fs::read_dir(&carpeta).unwrap().flatten()
            .filter(|e| e.file_name().to_string_lossy().contains("_exec_"))
            .count();
        assert_eq!(salidas, 1);
        assert_eq!(borrar_en(&carpeta, id)["ok"], true);
        assert_eq!(listar_en(&carpeta)["scripts"].as_array().unwrap().len(), 0);
    }

    #[tokio::test]
    async fn timeout_corta_la_ejecucion() {
        if cfg!(windows) { return; }
        let carpeta = carpeta_temporal("timeout");
        let id = "44444444-4444-4444-4444-444444444444";
        let mut comando = comando_subida(id, "sleep 30");
        comando["tiempo_max_seg"] = serde_json::json!(1);
        assert_eq!(subir_en(&carpeta, &comando)["ok"], true);
        assert_eq!(ejecutar_en(&carpeta, id, "manual")["ok"], true);
        for _ in 0..100 {
            if !en_curso().lock().unwrap().contains_key(id) { break; }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        let salida = ver_salida_en(&carpeta, id);
        assert_eq!(salida["ultima_ejecucion"]["estado"], "timeout");
    }
}
