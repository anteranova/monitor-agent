// Conexión remota SSH (Linux) / RDP (Windows) desde la web.
//
// Seguridad:
// - Solo se conecta a 127.0.0.1:22 (SSH) o 127.0.0.1:3389 (RDP) de
//   esta misma máquina. Nunca a una IP que pida el navegador: no
//   hay pivote hacia la red interna del cliente.
// - El centro es un relevo ciego: navegador y agente hacen ECDH
//   P-256 efímero y cifran cada mensaje con AES-256-GCM (HKDF-
//   SHA256, nonce por contador y dirección, AAD = id de sesión).
//   Las credenciales SSH/RDP viajan solo dentro de ese canal, no
//   se guardan en ningún sitio y mueren con la sesión.
// - Sin login automático: el usuario escribe sus credenciales en
//   la web en cada conexión. En SSH la huella de la clave del
//   servidor se le muestra antes de pedirle las credenciales.
// - Límites: máximo 2 sesiones, 60 min por sesión y 15 min de
//   inactividad. Al caer el canal con el centro, la sesión muere.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use base64::Engine as _;
use serde_json::{json, Value};
use tokio::sync::mpsc;

const MAX_SESIONES: usize = 2;
const DURACION_MAX: Duration = Duration::from_secs(60 * 60);
const INACTIVIDAD_MAX: Duration = Duration::from_secs(15 * 60);
const ESPERA_CLAVE: Duration = Duration::from_secs(60);
const ESPERA_CREDENCIALES: Duration = Duration::from_secs(5 * 60);

fn b64(datos: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(datos)
}
fn desb64(texto: &str) -> Option<Vec<u8>> {
    base64::engine::general_purpose::STANDARD.decode(texto).ok()
}

/// Mensaje que llega a una sesión viva: del navegador (ya descifrado
/// o la clave pública inicial) o la orden de cerrar del centro.
enum MensajeSesion {
    ClaveNavegador(Vec<u8>),
    Datos(Value),
    Cerrar,
}

fn sesiones() -> &'static Mutex<HashMap<String, mpsc::UnboundedSender<MensajeSesion>>> {
    static SESIONES: OnceLock<Mutex<HashMap<String, mpsc::UnboundedSender<MensajeSesion>>>> =
        OnceLock::new();
    SESIONES.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Canal cifrado extremo a extremo con el navegador.
struct Canal {
    cifrador: Aes256Gcm,
    sesion_id: String,
    contador_envio: u64,
    ultimo_contador_recepcion: Option<u64>,
}

impl Canal {
    fn nuevo(secreto_compartido: &[u8], sesion_id: &str) -> Self {
        let hkdf = hkdf::Hkdf::<sha2::Sha256>::new(
            Some(sesion_id.as_bytes()),
            secreto_compartido,
        );
        let mut clave = [0u8; 32];
        hkdf.expand(b"farant-conexion-remota-v1", &mut clave)
            .expect("hkdf 32 bytes");
        Self {
            cifrador: Aes256Gcm::new_from_slice(&clave).expect("clave AES-256"),
            sesion_id: sesion_id.to_string(),
            contador_envio: 0,
            ultimo_contador_recepcion: None,
        }
    }

    /// Cifra un mensaje JSON para el navegador: base64(nonce||ct).
    /// Nonce: dirección 1 (agente→navegador) + contador creciente.
    fn cifrar(&mut self, mensaje: &Value) -> Option<String> {
        let mut nonce = [0u8; 12];
        nonce[0] = 1;
        nonce[4..].copy_from_slice(&self.contador_envio.to_be_bytes());
        self.contador_envio += 1;
        let claro = serde_json::to_vec(mensaje).ok()?;
        let cifrado = self
            .cifrador
            .encrypt(
                Nonce::from_slice(&nonce),
                Payload { msg: &claro, aad: self.sesion_id.as_bytes() },
            )
            .ok()?;
        let mut salida = nonce.to_vec();
        salida.extend_from_slice(&cifrado);
        Some(b64(&salida))
    }

    /// Solo para pruebas: descifra como lo haría el navegador
    /// (dirección 1, agente→navegador).
    #[cfg(test)]
    fn descifrar_como_navegador(&mut self, texto: &str) -> Option<Value> {
        let datos = desb64(texto)?;
        if datos.len() < 12 + 16 || datos[0] != 1 {
            return None;
        }
        let contador = u64::from_be_bytes(datos[4..12].try_into().ok()?);
        if let Some(ultimo) = self.ultimo_contador_recepcion {
            if contador <= ultimo {
                return None;
            }
        }
        let claro = self
            .cifrador
            .decrypt(
                Nonce::from_slice(&datos[..12]),
                Payload { msg: &datos[12..], aad: self.sesion_id.as_bytes() },
            )
            .ok()?;
        self.ultimo_contador_recepcion = Some(contador);
        serde_json::from_slice(&claro).ok()
    }

    /// Descifra un mensaje del navegador. Dirección 0 y contador
    /// estrictamente creciente: nada de replays.
    fn descifrar(&mut self, texto: &str) -> Option<Value> {
        let datos = desb64(texto)?;
        if datos.len() < 12 + 16 || datos[0] != 0 {
            return None;
        }
        let contador = u64::from_be_bytes(datos[4..12].try_into().ok()?);
        if let Some(ultimo) = self.ultimo_contador_recepcion {
            if contador <= ultimo {
                return None;
            }
        }
        let claro = self
            .cifrador
            .decrypt(
                Nonce::from_slice(&datos[..12]),
                Payload { msg: &datos[12..], aad: self.sesion_id.as_bytes() },
            )
            .ok()?;
        self.ultimo_contador_recepcion = Some(contador);
        serde_json::from_slice(&claro).ok()
    }
}

/// Emisor hacia el navegador a través del centro (relevo ciego).
#[derive(Clone)]
struct Emisor {
    salida: mpsc::UnboundedSender<Value>,
    sesion_id: String,
    canal: std::sync::Arc<Mutex<Option<Canal>>>,
}

impl Emisor {
    fn enviar_claro(&self, accion: &str, extra: Value) {
        let mut mensaje = json!({
            "tipo": "conexion_remota",
            "sesion_id": self.sesion_id,
            "accion": accion,
        });
        if let (Some(destino), Some(origen)) = (mensaje.as_object_mut(), extra.as_object()) {
            for (k, v) in origen {
                destino.insert(k.clone(), v.clone());
            }
        }
        let _ = self.salida.send(mensaje);
    }

    /// Envía un mensaje cifrado extremo a extremo al navegador.
    fn enviar(&self, mensaje: Value) {
        let datos = {
            let mut guardia = self.canal.lock().unwrap();
            match guardia.as_mut() {
                Some(canal) => canal.cifrar(&mensaje),
                None => None,
            }
        };
        if let Some(datos) = datos {
            self.enviar_claro("datos", json!({ "datos": datos }));
        }
    }

    fn error(&self, texto: &str) {
        self.enviar(json!({ "tipo": "error", "mensaje": texto }));
    }
}

/// Punto de entrada desde procesar_comando: comandos del centro
/// {tipo:"conexion_remota", accion: abrir|clave_navegador|datos|cerrar}.
pub fn procesar(comando: &Value, salida: &mpsc::UnboundedSender<Value>) {
    let Some(sesion_id) = comando.get("sesion_id").and_then(|v| v.as_str()) else {
        return;
    };
    let sesion_id = sesion_id.to_string();
    match comando.get("accion").and_then(|v| v.as_str()) {
        Some("abrir") => {
            let protocolo = comando
                .get("protocolo")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let (tx, rx) = mpsc::unbounded_channel::<MensajeSesion>();
            {
                let mut mapa = sesiones().lock().unwrap();
                if mapa.len() >= MAX_SESIONES || mapa.contains_key(&sesion_id) {
                    drop(mapa);
                    let _ = salida.send(json!({
                        "tipo": "conexion_remota", "sesion_id": sesion_id,
                        "accion": "error",
                        "mensaje": "Ya hay sesiones remotas abiertas en este servidor."
                    }));
                    return;
                }
                mapa.insert(sesion_id.clone(), tx);
            }
            let salida = salida.clone();
            tokio::spawn(async move {
                sesion(sesion_id, protocolo, rx, salida).await;
            });
        }
        Some("clave_navegador") => {
            if let Some(clave) = comando
                .get("clave_publica")
                .and_then(|v| v.as_str())
                .and_then(desb64)
            {
                enviar_a_sesion(&sesion_id, MensajeSesion::ClaveNavegador(clave));
            }
        }
        Some("datos") => {
            // El descifrado lo hace la propia sesión (tiene la clave);
            // aquí solo se reenvía el texto cifrado tal cual.
            if let Some(datos) = comando.get("datos").and_then(|v| v.as_str()) {
                enviar_a_sesion(
                    &sesion_id,
                    MensajeSesion::Datos(json!({ "__cifrado": datos })),
                );
            }
        }
        Some("cerrar") => enviar_a_sesion(&sesion_id, MensajeSesion::Cerrar),
        _ => {}
    }
}

fn enviar_a_sesion(sesion_id: &str, mensaje: MensajeSesion) {
    let tx = sesiones().lock().unwrap().get(sesion_id).cloned();
    if let Some(tx) = tx {
        let _ = tx.send(mensaje);
    }
}

/// Cierra todas las sesiones (p. ej. si el centro ordena parar).
#[allow(dead_code)]
pub fn cerrar_todas() {
    let mapa = sesiones().lock().unwrap();
    for tx in mapa.values() {
        let _ = tx.send(MensajeSesion::Cerrar);
    }
}

async fn sesion(
    sesion_id: String,
    protocolo: String,
    mut rx: mpsc::UnboundedReceiver<MensajeSesion>,
    salida: mpsc::UnboundedSender<Value>,
) {
    let emisor = Emisor {
        salida: salida.clone(),
        sesion_id: sesion_id.clone(),
        canal: std::sync::Arc::new(Mutex::new(None)),
    };
    let resultado = sesion_interna(&protocolo, rx, &emisor).await;
    if let Err(texto) = resultado {
        // Antes de tener canal cifrado el error va en claro (solo
        // metadatos, nunca credenciales ni contenido).
        let con_canal = emisor.canal.lock().unwrap().is_some();
        if con_canal {
            emisor.error(&texto);
        } else {
            emisor.enviar_claro("error", json!({ "mensaje": texto }));
        }
    }
    sesiones().lock().unwrap().remove(&sesion_id);
    emisor.enviar_claro("cerrado", json!({}));
}

async fn sesion_interna(
    protocolo: &str,
    mut rx: mpsc::UnboundedReceiver<MensajeSesion>,
    emisor: &Emisor,
) -> Result<(), String> {
    // El protocolo lo manda el sistema operativo de esta máquina,
    // no el navegador: SSH en Linux, RDP en Windows.
    let esperado = if cfg!(windows) { "rdp" } else { "ssh" };
    if protocolo != esperado {
        return Err(format!(
            "Este servidor usa {} para la conexión remota.",
            esperado.to_uppercase()
        ));
    }

    // ECDH P-256 efímero: clave pública al navegador (vía centro,
    // que no puede descifrar nada con ella) y espera de la suya.
    let secreto = p256::ecdh::EphemeralSecret::random(&mut rand_core::OsRng);
    let publica = p256::EncodedPoint::from(secreto.public_key());
    emisor.enviar_claro(
        "clave",
        json!({ "clave_publica": b64(publica.as_bytes()) }),
    );
    let clave_navegador = tokio::time::timeout(ESPERA_CLAVE, async {
        loop {
            match rx.recv().await {
                Some(MensajeSesion::ClaveNavegador(clave)) => return Some(clave),
                Some(MensajeSesion::Cerrar) | None => return None,
                _ => continue,
            }
        }
    })
    .await
    .ok()
    .flatten()
    .ok_or("La conexión no se completó a tiempo.")?;
    let publica_navegador = p256::PublicKey::from_sec1_bytes(&clave_navegador)
        .map_err(|_| "Clave del navegador no válida.".to_string())?;
    let compartido = secreto.diffie_hellman(&publica_navegador);
    {
        let mut guardia = emisor.canal.lock().unwrap();
        *guardia = Some(Canal::nuevo(
            compartido.raw_secret_bytes(),
            &emisor.sesion_id,
        ));
    }

    // A partir de aquí todo viaja cifrado. Los mensajes del
    // navegador llegan envueltos como {"__cifrado": "..."} y se
    // descifran en un canal intermedio para el manejador.
    let (tx_claro, rx_claro) = mpsc::unbounded_channel::<Value>();
    let canal_rx = emisor.canal.clone();
    let puente = tokio::spawn(async move {
        let mut rx = rx;
        while let Some(mensaje) = rx.recv().await {
            match mensaje {
                MensajeSesion::Datos(valor) => {
                    let texto = valor
                        .get("__cifrado")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    let claro = {
                        let mut guardia = canal_rx.lock().unwrap();
                        guardia.as_mut().and_then(|c| c.descifrar(&texto))
                    };
                    match claro {
                        Some(claro) => {
                            if tx_claro.send(claro).is_err() {
                                break;
                            }
                        }
                        // Mensaje que no descifra: se corta la sesión.
                        None => break,
                    }
                }
                MensajeSesion::Cerrar => break,
                MensajeSesion::ClaveNavegador(_) => {}
            }
        }
    });

    let resultado = manejador_protocolo(rx_claro, emisor).await;
    puente.abort();
    resultado
}

#[cfg(unix)]
async fn manejador_protocolo(
    rx: mpsc::UnboundedReceiver<Value>,
    emisor: &Emisor,
) -> Result<(), String> {
    ssh::sesion_ssh(rx, emisor).await
}

#[cfg(windows)]
async fn manejador_protocolo(
    rx: mpsc::UnboundedReceiver<Value>,
    emisor: &Emisor,
) -> Result<(), String> {
    rdp::sesion_rdp(rx, emisor).await
}

/// Espera el mensaje de credenciales del navegador.
async fn esperar_credenciales(
    rx: &mut mpsc::UnboundedReceiver<Value>,
) -> Result<Value, String> {
    tokio::time::timeout(ESPERA_CREDENCIALES, async {
        loop {
            match rx.recv().await {
                Some(valor)
                    if valor.get("tipo").and_then(|v| v.as_str())
                        == Some("credenciales") =>
                {
                    return Some(valor)
                }
                Some(valor)
                    if valor.get("tipo").and_then(|v| v.as_str())
                        == Some("cerrar") =>
                {
                    return None
                }
                Some(_) => continue,
                None => return None,
            }
        }
    })
    .await
    .ok()
    .flatten()
    .ok_or_else(|| "Conexión cancelada.".to_string())
}

/// Espera el mensaje de inicio (RDP directo, sin credenciales).
async fn esperar_inicio(
    rx: &mut mpsc::UnboundedReceiver<Value>,
) -> Result<Value, String> {
    tokio::time::timeout(ESPERA_CREDENCIALES, async {
        loop {
            match rx.recv().await {
                Some(valor)
                    if matches!(
                        valor.get("tipo").and_then(|v| v.as_str()),
                        Some("iniciar") | Some("credenciales")
                    ) =>
                {
                    return Some(valor)
                }
                Some(valor)
                    if valor.get("tipo").and_then(|v| v.as_str())
                        == Some("cerrar") =>
                {
                    return None
                }
                Some(_) => continue,
                None => return None,
            }
        }
    })
    .await
    .ok()
    .flatten()
    .ok_or_else(|| "Conexión cancelada.".to_string())
}

fn texto<'a>(valor: &'a Value, clave: &str) -> &'a str {
    valor.get(clave).and_then(|v| v.as_str()).unwrap_or("")
}
fn numero(valor: &Value, clave: &str, defecto: u64) -> u64 {
    valor.get(clave).and_then(|v| v.as_u64()).unwrap_or(defecto)
}

// ===== SSH en Linux (cliente russh contra 127.0.0.1:22) =====
#[cfg(unix)]
mod ssh {
    use super::*;
    use std::sync::Arc;

    struct Manejador {
        huella: Arc<Mutex<Option<(String, String)>>>,
    }

    impl russh::client::Handler for Manejador {
        type Error = russh::Error;

        async fn check_server_key(
            &mut self,
            clave: &russh::keys::ssh_key::PublicKey,
        ) -> Result<bool, Self::Error> {
            // Se acepta para poder enseñar la huella al usuario
            // ANTES de que envíe credenciales: si no la reconoce,
            // cancela y no se ha autenticado nada todavía.
            let huella = clave
                .fingerprint(russh::keys::ssh_key::HashAlg::Sha256)
                .to_string();
            *self.huella.lock().unwrap() =
                Some((huella, clave.algorithm().to_string()));
            Ok(true)
        }
    }

    pub async fn sesion_ssh(
        rx: mpsc::UnboundedReceiver<Value>,
        emisor: &Emisor,
    ) -> Result<(), String> {
        sesion_ssh_en(rx, emisor, 22).await
    }

    pub async fn sesion_ssh_en(
        mut rx: mpsc::UnboundedReceiver<Value>,
        emisor: &Emisor,
        puerto: u16,
    ) -> Result<(), String> {
        let huella = Arc::new(Mutex::new(None));
        // Sin inactivity_timeout de russh: cortaba a los 120 s
        // mientras el usuario confirmaba la huella o escribía las
        // credenciales (hay 5 min para eso) y en sesiones tranquilas.
        // Los límites los ponen ESPERA_CREDENCIALES (5 min),
        // INACTIVIDAD_MAX (15 min) y DURACION_MAX (60 min). El
        // keepalive cada 30 s mantiene viva la conexión TCP;
        // keepalive_max 0 = no desconectar si el sshd no contesta
        // a los keepalive (algunos no lo hacen).
        let config = Arc::new(russh::client::Config {
            inactivity_timeout: None,
            keepalive_interval: Some(Duration::from_secs(30)),
            keepalive_max: 0,
            ..Default::default()
        });
        let mut sesion = tokio::time::timeout(
            Duration::from_secs(15),
            russh::client::connect(
                config,
                ("127.0.0.1", puerto),
                Manejador { huella: huella.clone() },
            ),
        )
        .await
        .map_err(|_| "El servidor SSH local no responde.".to_string())?
        .map_err(|_| {
            "No se pudo conectar con el servidor SSH de esta máquina (127.0.0.1:22). \
             ¿Está instalado y en marcha?"
                .to_string()
        })?;

        let (huella_txt, algoritmo) = huella
            .lock()
            .unwrap()
            .clone()
            .unwrap_or_else(|| ("desconocida".into(), "".into()));
        emisor.enviar(json!({
            "tipo": "huella_ssh",
            "huella": huella_txt,
            "algoritmo": algoritmo,
        }));

        // Las credenciales llegan solo si el usuario confirma la
        // huella en la web. No se guardan: viven en esta tarea.
        let credenciales = esperar_credenciales(&mut rx).await?;
        let usuario = texto(&credenciales, "usuario").trim().to_string();
        if usuario.is_empty() || usuario.len() > 128 {
            return Err("Pon un usuario SSH válido.".into());
        }
        let password = texto(&credenciales, "password").to_string();
        let clave_privada = texto(&credenciales, "clave_privada").to_string();
        let columnas = numero(&credenciales, "columnas", 80).clamp(20, 400) as u32;
        let filas = numero(&credenciales, "filas", 24).clamp(5, 200) as u32;

        let autenticado = if !clave_privada.trim().is_empty() {
            let frase = texto(&credenciales, "frase_clave");
            let clave = russh::keys::decode_secret_key(
                &clave_privada,
                if frase.is_empty() { None } else { Some(frase) },
            )
            .map_err(|_| "La clave privada no se pudo leer (¿frase de clave?).".to_string())?;
            let hash = sesion
                .best_supported_rsa_hash()
                .await
                .ok()
                .flatten()
                .flatten();
            sesion
                .authenticate_publickey(
                    &usuario,
                    russh::keys::PrivateKeyWithHashAlg::new(Arc::new(clave), hash),
                )
                .await
                .map(|r| r.success())
                .unwrap_or(false)
        } else {
            let mut ok = sesion
                .authenticate_password(&usuario, &password)
                .await
                .map(|r| r.success())
                .unwrap_or(false);
            if !ok {
                // Muchos sshd solo aceptan keyboard-interactive.
                ok = autenticar_interactivo(&mut sesion, &usuario, &password).await;
            }
            ok
        };
        if !autenticado {
            return Err("Autenticación SSH rechazada: revisa usuario y contraseña o clave.".into());
        }

        let mut canal = sesion
            .channel_open_session()
            .await
            .map_err(|_| "No se pudo abrir la sesión SSH.".to_string())?;
        canal
            .request_pty(false, "xterm-256color", columnas, filas, 0, 0, &[])
            .await
            .map_err(|_| "No se pudo pedir el terminal SSH.".to_string())?;
        canal
            .request_shell(false)
            .await
            .map_err(|_| "No se pudo abrir la shell SSH.".to_string())?;
        emisor.enviar(json!({ "tipo": "conectado", "protocolo": "ssh" }));

        let inicio = Instant::now();
        let mut ultima_actividad = Instant::now();
        loop {
            if inicio.elapsed() > DURACION_MAX {
                emisor.enviar(json!({
                    "tipo": "cerrado",
                    "motivo": "Sesión cerrada al llegar al límite de 60 minutos."
                }));
                break;
            }
            if ultima_actividad.elapsed() > INACTIVIDAD_MAX {
                emisor.enviar(json!({
                    "tipo": "cerrado",
                    "motivo": "Sesión cerrada por inactividad (15 minutos)."
                }));
                break;
            }
            tokio::select! {
                mensaje = rx.recv() => {
                    let Some(mensaje) = mensaje else { break };
                    ultima_actividad = Instant::now();
                    match mensaje.get("tipo").and_then(|v| v.as_str()) {
                        Some("entrada") => {
                            if let Some(datos) = mensaje.get("datos")
                                .and_then(|v| v.as_str()).and_then(desb64) {
                                if datos.len() <= 64 * 1024 {
                                    let _ = canal.data(&datos[..]).await;
                                }
                            }
                        }
                        Some("redimensionar") => {
                            let c = numero(&mensaje, "columnas", 80).clamp(20, 400) as u32;
                            let f = numero(&mensaje, "filas", 24).clamp(5, 200) as u32;
                            let _ = canal.window_change(c, f, 0, 0).await;
                        }
                        Some("cerrar") => break,
                        _ => {}
                    }
                }
                evento = canal.wait() => {
                    match evento {
                        Some(russh::ChannelMsg::Data { data }) => {
                            ultima_actividad = Instant::now();
                            emisor.enviar(json!({
                                "tipo": "salida", "datos": b64(&data)
                            }));
                        }
                        Some(russh::ChannelMsg::ExtendedData { data, .. }) => {
                            ultima_actividad = Instant::now();
                            emisor.enviar(json!({
                                "tipo": "salida", "datos": b64(&data)
                            }));
                        }
                        Some(russh::ChannelMsg::ExitStatus { .. })
                        | Some(russh::ChannelMsg::Eof)
                        | Some(russh::ChannelMsg::Close)
                        | None => break,
                        _ => {}
                    }
                }
                _ = tokio::time::sleep(Duration::from_secs(20)) => {}
            }
        }
        let _ = canal.eof().await;
        let _ = canal.close().await;
        let _ = sesion
            .disconnect(russh::Disconnect::ByApplication, "", "es")
            .await;
        Ok(())
    }

    async fn autenticar_interactivo(
        sesion: &mut russh::client::Handle<Manejador>,
        usuario: &str,
        password: &str,
    ) -> bool {
        use russh::client::KeyboardInteractiveAuthResponse as Resp;
        let mut respuesta = match sesion
            .authenticate_keyboard_interactive_start(usuario, None::<String>)
            .await
        {
            Ok(r) => r,
            Err(_) => return false,
        };
        for _ in 0..5 {
            match respuesta {
                Resp::Success => return true,
                Resp::Failure { .. } => return false,
                Resp::InfoRequest { prompts, .. } => {
                    let respuestas =
                        prompts.iter().map(|_| password.to_string()).collect();
                    match sesion
                        .authenticate_keyboard_interactive_respond(respuestas)
                        .await
                    {
                        Ok(r) => respuesta = r,
                        Err(_) => return false,
                    }
                }
            }
        }
        false
    }
}

// ===== RDP en Windows (cliente IronRDP contra 127.0.0.1:3389) =====
#[cfg(windows)]
mod rdp {
    use super::*;
    use std::io::{Read as _, Write as _};
    use std::net::TcpStream;

    use ironrdp::connector::connection_activation::{
        ConnectionActivationSequence, ConnectionActivationState,
    };
    use ironrdp::connector::{self, ClientConnector, ConnectionResult, Credentials, Sequence as _};
    use ironrdp::core::WriteBuf;
    use ironrdp::displaycontrol::client::DisplayControlClient;
    use ironrdp::dvc::DrdynvcClient;
    use ironrdp::graphics::image_processing::PixelFormat;
    use ironrdp::input::{Database, MouseButton, MousePosition, Operation, Scancode, WheelRotations};
    use ironrdp::pdu::gcc::KeyboardType;
    use ironrdp::pdu::geometry::InclusiveRectangle;
    use ironrdp::pdu::rdp::capability_sets::MajorPlatformType;
    use ironrdp::pdu::rdp::client_info::{PerformanceFlags, TimezoneInfo};
    use ironrdp::session::image::DecodedImage;
    use ironrdp::session::{ActiveStage, ActiveStageOutput};

    type FlujoTls = rustls::StreamOwned<rustls::ClientConnection, TcpStream>;
    type Enmarcado = ironrdp_blocking::Framed<FlujoTls>;

    pub async fn sesion_rdp(
        mut rx: mpsc::UnboundedReceiver<Value>,
        emisor: &Emisor,
    ) -> Result<(), String> {
        // RDP conecta directamente y Windows pide las credenciales
        // dentro de la sesión (login gráfico). Sin login automático
        // y sin que Farant vea ni guarde ninguna contraseña.
        let inicio = esperar_inicio(&mut rx).await?;
        // Por defecto 1920x1080; la web puede pedir otra al conectar
        // y cambiarla en caliente desde la botonera (hasta 2560x1440).
        let ancho = (numero(&inicio, "ancho", 1920).clamp(800, 2560) / 2 * 2) as u16;
        let alto = (numero(&inicio, "alto", 1080).clamp(600, 1440) / 2 * 2) as u16;

        // Puente async -> hilo bloqueante de IronRDP.
        let (tx_entrada, rx_entrada) = std::sync::mpsc::channel::<Value>();
        let puente = tokio::spawn(async move {
            while let Some(mensaje) = rx.recv().await {
                let cerrar = mensaje.get("tipo").and_then(|v| v.as_str())
                    == Some("cerrar");
                if tx_entrada.send(mensaje).is_err() || cerrar {
                    break;
                }
            }
        });

        let emisor_hilo = emisor.clone();
        // Hilo propio con pila amplia: IronRDP/sspi anidan mucho y
        // la pila por defecto de spawn_blocking se quedaba corta
        // (la sesión moría nada más conectar). Y catch_unwind para
        // que un panic de la librería no mate la sesión sin
        // explicación: se registra el motivo y se avisa en claro.
        let (tx_resultado, rx_resultado) = tokio::sync::oneshot::channel();
        let hilo = std::thread::Builder::new()
            .name("farant-rdp".into())
            .stack_size(16 * 1024 * 1024)
            .spawn(move || {
                let resultado = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    bucle_rdp(ancho, alto, rx_entrada, &emisor_hilo)
                }));
                let resultado = match resultado {
                    Ok(r) => r,
                    Err(panico) => {
                        let motivo = panico
                            .downcast_ref::<&str>()
                            .map(|s| s.to_string())
                            .or_else(|| panico.downcast_ref::<String>().cloned())
                            .unwrap_or_else(|| "sin detalle".into());
                        eprintln!("RDP: panic en la sesión: {motivo}");
                        Err("La sesión de Escritorio remoto se interrumpió; \
                             vuelve a intentarlo."
                            .to_string())
                    }
                };
                let _ = tx_resultado.send(resultado);
            });
        if hilo.is_err() {
            return Err("No se pudo iniciar la sesión de Escritorio remoto.".into());
        }
        let resultado = rx_resultado
            .await
            .map_err(|_| "La sesión de Escritorio remoto se interrumpió.".to_string())?;
        puente.abort();
        resultado
    }

    fn bucle_rdp(
        ancho: u16,
        alto: u16,
        rx_entrada: std::sync::mpsc::Receiver<Value>,
        emisor: &Emisor,
    ) -> Result<(), String> {
        let config = connector::Config {
            // Sin credenciales: login gráfico de Windows dentro de
            // la sesión. TLS sí, CredSSP/NLA no (pediría las
            // credenciales antes de conectar).
            credentials: Credentials::UsernamePassword {
                username: String::new(),
                password: String::new(),
            },
            domain: None,
            enable_tls: true,
            enable_credssp: false,
            keyboard_type: KeyboardType::IbmEnhanced,
            keyboard_subtype: 0,
            // Distribución española: el identificador de teclado es
            // 0x0000040A (KBDSP). 0x0C0A es el LANGID es-ES de
            // ordenación tradicional, no una distribución: Windows
            // no lo reconoce y la sesión caía a teclado inglés.
            keyboard_layout: 0x0000_040A,
            keyboard_functional_keys_count: 12,
            ime_file_name: String::new(),
            dig_product_id: String::new(),
            desktop_size: connector::DesktopSize { width: ancho, height: alto },
            bitmap: None,
            client_build: 0,
            client_name: "Farant".to_owned(),
            client_dir: "C:\\Windows\\System32\\mstscax.dll".to_owned(),
            platform: MajorPlatformType::WINDOWS,
            enable_server_pointer: true,
            request_data: None,
            autologon: false,
            enable_audio_playback: false,
            pointer_software_rendering: true,
            performance_flags: PerformanceFlags::default(),
            desktop_scale_factor: 0,
            hardware_id: None,
            license_cache: None,
            timezone_info: TimezoneInfo::default(),
        };

        let tcp = TcpStream::connect(("127.0.0.1", 3389)).map_err(|_| {
            "No se pudo conectar con Escritorio remoto de esta máquina (127.0.0.1:3389). \
             ¿Está activado en Windows?"
                .to_string()
        })?;
        // Durante la negociación inicial Windows puede tardar más
        // de 100 ms en responder (p. ej. justo tras activar RDP):
        // con el timeout corto de la sesión activa, la primera
        // lectura vencía y la conexión se rechazaba. Timeout
        // amplio hasta conectar; el corto se pone después.
        tcp.set_read_timeout(Some(Duration::from_secs(15)))
            .map_err(|_| "No se pudo preparar la conexión con Escritorio remoto.".to_string())?;
        tcp.set_nodelay(true).ok();
        let direccion_local = tcp
            .local_addr()
            .map_err(|_| "Error de red RDP.".to_string())?;

        let mut enmarcado = ironrdp_blocking::Framed::new(tcp);
        // Canal dinámico DisplayControl: es lo que permite cambiar
        // la resolución en caliente desde la botonera de la web.
        // Sin él, encode_resize no tiene canal y no hace nada.
        let mut conector = ClientConnector::new(config, direccion_local).with_static_channel(
            DrdynvcClient::new()
                .with_dynamic_channel(DisplayControlClient::new(|_capacidades| Ok(Vec::new()))),
        );
        let debe_actualizar = ironrdp_blocking::connect_begin(&mut enmarcado, &mut conector)
            .map_err(|e| {
                eprintln!("RDP: negociación inicial rechazada: {e}");
                "Windows no aceptó la conexión de Escritorio remoto. \
                 Comprueba que está activado en Configuración > Sistema > \
                 Escritorio remoto y vuelve a intentarlo."
                    .to_string()
            })?;
        let flujo_inicial = enmarcado.into_inner_no_leftover();
        let (flujo_tls, clave_publica_servidor, huella_cert) = subir_tls(flujo_inicial)?;
        let actualizado = ironrdp_blocking::mark_as_upgraded(debe_actualizar, &mut conector);
        let mut enmarcado = ironrdp_blocking::Framed::new(flujo_tls);
        let mut cliente_red = sspi::network_client::reqwest_network_client::ReqwestNetworkClient;
        let resultado_conexion: ConnectionResult = ironrdp_blocking::connect_finalize(
            actualizado,
            &mut enmarcado,
            conector,
            "localhost".into(),
            clave_publica_servidor,
            &mut cliente_red,
            None,
        )
        .map_err(|e| {
            eprintln!("RDP: no se pudo completar la conexión: {e}");
            "No se pudo completar la conexión de Escritorio remoto. \
             Si Windows pide autenticación a nivel de red (NLA), \
             desactívala en Propiedades del sistema > Acceso remoto \
             para poder conectar directamente."
                .to_string()
        })?;

        // Ya conectado: timeout corto para que el bucle pueda
        // atender la entrada del navegador entre tramas.
        enmarcado
            .get_inner_mut()
            .0
            .sock
            .set_read_timeout(Some(Duration::from_millis(100)))
            .ok();

        let ancho_real = resultado_conexion.desktop_size.width;
        let alto_real = resultado_conexion.desktop_size.height;
        let mut imagen = DecodedImage::new(PixelFormat::RgbA32, ancho_real, alto_real);
        let mut etapa = ActiveStage::new(resultado_conexion);
        let mut entrada = Database::new();
        emisor.enviar(json!({
            "tipo": "conectado",
            "protocolo": "rdp",
            "ancho": ancho_real,
            "alto": alto_real,
            "huella_certificado": huella_cert,
        }));

        let inicio = Instant::now();
        let mut ultima_actividad = Instant::now();
        // Primera trama completa: el canvas de la web nace con la
        // imagen entera; después solo viajan los rectángulos sucios.
        let mut sucio: Option<InclusiveRectangle> = Some(InclusiveRectangle {
            left: 0,
            top: 0,
            right: ancho_real - 1,
            bottom: alto_real - 1,
        });
        let mut ultimo_envio = Instant::now();
        // Resolución pedida desde la web y aún no enviada porque el
        // canal DisplayControl todavía no estaba conectado.
        let mut resolucion_pendiente: Option<(u32, u32)> = None;
        let mut ultimo_intento_resolucion = Instant::now();

        loop {
            if inicio.elapsed() > DURACION_MAX {
                emisor.enviar(json!({
                    "tipo": "cerrado",
                    "motivo": "Sesión cerrada al llegar al límite de 60 minutos."
                }));
                break;
            }
            if ultima_actividad.elapsed() > INACTIVIDAD_MAX {
                emisor.enviar(json!({
                    "tipo": "cerrado",
                    "motivo": "Sesión cerrada por inactividad (15 minutos)."
                }));
                break;
            }

            // Entrada del navegador (ratón, teclado, rueda, cerrar).
            loop {
                match rx_entrada.try_recv() {
                    Ok(mensaje) => {
                        ultima_actividad = Instant::now();
                        if mensaje.get("tipo").and_then(|v| v.as_str()) == Some("cerrar") {
                            return Ok(());
                        }
                        if mensaje.get("tipo").and_then(|v| v.as_str()) == Some("resolucion") {
                            let ancho = (numero(&mensaje, "ancho", 1920).clamp(800, 2560) / 2 * 2) as u32;
                            let alto = (numero(&mensaje, "alto", 1080).clamp(600, 1440) / 2 * 2) as u32;
                            if ancho != imagen.width() as u32 || alto != imagen.height() as u32 {
                                resolucion_pendiente = Some((ancho, alto));
                                ultimo_intento_resolucion =
                                    Instant::now() - Duration::from_secs(2);
                            }
                            continue;
                        }
                        if let Some(operaciones) = operaciones_de(&mensaje) {
                            let eventos = entrada.apply(operaciones);
                            if !eventos.is_empty() {
                                match etapa.process_fastpath_input(&mut imagen, &eventos) {
                                    Ok(salidas) => {
                                        for salida in salidas {
                                            match salida {
                                                ActiveStageOutput::ResponseFrame(trama) => {
                                                    enmarcado.write_all(&trama).map_err(|_| {
                                                        "Se cortó la conexión de Escritorio remoto.".to_string()
                                                    })?;
                                                }
                                                ActiveStageOutput::GraphicsUpdate(rect) => {
                                                    sucio = Some(unir(sucio, rect));
                                                }
                                                _ => {}
                                            }
                                        }
                                    }
                                    Err(_) => {}
                                }
                            }
                        }
                    }
                    Err(std::sync::mpsc::TryRecvError::Empty) => break,
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => return Ok(()),
                }
            }

            // Resolución pedida: se manda por el canal DisplayControl
            // en cuanto esté conectado (suele estarlo enseguida; si
            // el usuario pulsa nada más entrar, se reintenta).
            if let Some((ancho, alto)) = resolucion_pendiente {
                if ultimo_intento_resolucion.elapsed() >= Duration::from_secs(1) {
                    ultimo_intento_resolucion = Instant::now();
                    match etapa.encode_resize(ancho, alto, None, None) {
                        Some(Ok(trama)) => {
                            enmarcado.write_all(&trama).map_err(|_| {
                                "Se cortó la conexión de Escritorio remoto.".to_string()
                            })?;
                            resolucion_pendiente = None;
                            // Windows responde con DeactivateAll y la
                            // reactivación de abajo aplica el tamaño.
                        }
                        Some(Err(e)) => {
                            eprintln!("RDP: no se pudo pedir el cambio de resolución: {e}");
                            resolucion_pendiente = None;
                            emisor.enviar(json!({
                                "tipo": "aviso",
                                "mensaje": "No se pudo cambiar la resolución; sigue la actual."
                            }));
                        }
                        None => {}
                    }
                }
            }

            // Tramas del servidor RDP.
            match enmarcado.read_pdu() {
                Ok((accion, carga)) => {
                    ultima_actividad = Instant::now();
                    // Un PDU que IronRDP no maneja (p. ej. un Update
                    // slow-path) no debe matar la sesión: se ignora
                    // y se sigue con las tramas fastpath.
                    let salidas = match etapa.process(&mut imagen, accion, &carga) {
                        Ok(salidas) => salidas,
                        Err(e) if e.to_string().contains("unhandled PDU") => {
                            eprintln!("RDP: PDU no manejado ignorado: {e}");
                            Vec::new()
                        }
                        Err(e) => {
                            eprintln!("RDP: error en la sesión: {e}");
                            return Err(
                                "Se interrumpió la sesión de Escritorio remoto; \
                                 vuelve a conectar."
                                    .into(),
                            );
                        }
                    };
                    for salida in salidas {
                        match salida {
                            ActiveStageOutput::ResponseFrame(trama) => {
                                enmarcado.write_all(&trama).map_err(|_| {
                                    "Se cortó la conexión de Escritorio remoto.".to_string()
                                })?;
                            }
                            ActiveStageOutput::GraphicsUpdate(rect) => {
                                sucio = Some(unir(sucio, rect));
                            }
                            ActiveStageOutput::Terminate(_) => return Ok(()),
                            ActiveStageOutput::DeactivateAll(secuencia) => {
                                // Cambio de resolución (o reactivación
                                // pedida por Windows): se completa la
                                // secuencia y la sesión sigue con el
                                // tamaño nuevo, sin reconectar.
                                let (ancho_nuevo, alto_nuevo) =
                                    reactivar(&mut enmarcado, *secuencia)?;
                                imagen = DecodedImage::new(
                                    PixelFormat::RgbA32,
                                    ancho_nuevo,
                                    alto_nuevo,
                                );
                                // Trama completa al nuevo tamaño.
                                sucio = Some(InclusiveRectangle {
                                    left: 0,
                                    top: 0,
                                    right: ancho_nuevo - 1,
                                    bottom: alto_nuevo - 1,
                                });
                                ultima_actividad = Instant::now();
                                emisor.enviar(json!({
                                    "tipo": "resolucion",
                                    "ancho": ancho_nuevo,
                                    "alto": alto_nuevo,
                                }));
                            }
                            _ => {}
                        }
                    }
                }
                Err(e)
                    if e.kind() == std::io::ErrorKind::WouldBlock
                        || e.kind() == std::io::ErrorKind::TimedOut => {}
                Err(_) => return Err("Se cortó la conexión de Escritorio remoto.".into()),
            }

            // Imagen: rectángulo sucio unido, RGBA comprimido con
            // gzip, como máximo ~20 envíos por segundo. Viaja en
            // bandas horizontales: una trama completa 1920x1080 de
            // una foto (login de Windows) supera, tras gzip y el
            // doble base64 del canal cifrado, el límite de mensaje
            // del centro (2 MB), que la descartaba en silencio y la
            // pantalla nacía con zonas negras que solo se pintaban
            // al mover el ratón (rectángulos pequeños).
            if sucio.is_some() && ultimo_envio.elapsed() >= Duration::from_millis(50) {
                let rect = sucio.take().unwrap();
                for mensaje in mensajes_imagen(&imagen, &rect) {
                    emisor.enviar(mensaje);
                }
                ultimo_envio = Instant::now();
            }
        }
        Ok(())
    }

    /// Completa la secuencia de desactivación-reactivación que
    /// Windows abre al cambiar la resolución: lee las PDUs de
    /// capacidades/finalización, responde y devuelve el tamaño de
    /// escritorio negociado. Las tramas que no sean de la secuencia
    /// (gráficos en vuelo) se descartan al leer por hint; el
    /// servidor repinta todo al reactivar.
    fn reactivar(
        enmarcado: &mut Enmarcado,
        mut secuencia: ConnectionActivationSequence,
    ) -> Result<(u16, u16), String> {
        // La reactivación puede tardar más que el timeout corto de
        // la sesión activa, igual que la negociación inicial.
        enmarcado
            .get_inner_mut()
            .0
            .sock
            .set_read_timeout(Some(Duration::from_secs(15)))
            .ok();
        let resultado = (|| {
            let mut buf = WriteBuf::new();
            loop {
                buf.clear();
                let escrito = match secuencia.next_pdu_hint() {
                    Some(hint) => {
                        let pdu = enmarcado.read_by_hint(hint).map_err(|e| {
                            eprintln!("RDP: reactivación, lectura fallida: {e}");
                            "Se interrumpió la sesión de Escritorio remoto; \
                             vuelve a conectar."
                                .to_string()
                        })?;
                        secuencia.step(&pdu, &mut buf)
                    }
                    None => secuencia.step_no_input(&mut buf),
                }
                .map_err(|e| {
                    eprintln!("RDP: reactivación fallida: {e}");
                    "Se interrumpió la sesión de Escritorio remoto; \
                     vuelve a conectar."
                        .to_string()
                })?;
                if let Some(longitud) = escrito.size() {
                    enmarcado.write_all(&buf[..longitud]).map_err(|_| {
                        "Se cortó la conexión de Escritorio remoto.".to_string()
                    })?;
                }
                if let ConnectionActivationState::Finalized { desktop_size, .. } =
                    secuencia.state
                {
                    return Ok((desktop_size.width, desktop_size.height));
                }
            }
        })();
        enmarcado
            .get_inner_mut()
            .0
            .sock
            .set_read_timeout(Some(Duration::from_millis(100)))
            .ok();
        resultado
    }

    fn unir(actual: Option<InclusiveRectangle>, nuevo: InclusiveRectangle) -> InclusiveRectangle {
        match actual {
            None => nuevo,
            Some(a) => InclusiveRectangle {
                left: a.left.min(nuevo.left),
                top: a.top.min(nuevo.top),
                right: a.right.max(nuevo.right),
                bottom: a.bottom.max(nuevo.bottom),
            },
        }
    }

    /// Tope de RGBA sin comprimir por banda. Tras gzip (en el peor
    /// caso, foto, apenas comprime) y el doble base64 (datos y
    /// paquete cifrado) cada mensaje queda muy por debajo del
    /// límite de 2 MB del centro.
    const MAX_RGBA_POR_BANDA: usize = 384 * 1024;

    fn mensajes_imagen(imagen: &DecodedImage, rect: &InclusiveRectangle) -> Vec<Value> {
        let ancho = (rect.right - rect.left + 1) as usize;
        let alto = (rect.bottom - rect.top + 1) as usize;
        let paso = imagen.stride();
        let datos = imagen.data();
        let filas_por_banda = (MAX_RGBA_POR_BANDA / (ancho * 4)).max(1);
        let mut mensajes = Vec::new();
        let mut fila = 0;
        while fila < alto {
            let filas = filas_por_banda.min(alto - fila);
            let mut rgba = Vec::with_capacity(ancho * filas * 4);
            let mut completa = true;
            for f in 0..filas {
                let inicio = (rect.top as usize + fila + f) * paso + rect.left as usize * 4;
                match datos.get(inicio..inicio + ancho * 4) {
                    Some(trozo) => rgba.extend_from_slice(trozo),
                    None => {
                        completa = false;
                        break;
                    }
                }
            }
            if !completa {
                break;
            }
            let mut codificador =
                flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
            if codificador.write_all(&rgba).is_err() {
                break;
            }
            let Ok(comprimido) = codificador.finish() else {
                break;
            };
            mensajes.push(json!({
                "tipo": "imagen",
                "x": rect.left,
                "y": rect.top as usize + fila,
                "ancho": ancho,
                "alto": filas,
                "datos": b64(&comprimido),
            }));
            fila += filas;
        }
        mensajes
    }

    fn operaciones_de(mensaje: &Value) -> Option<Vec<Operation>> {
        match mensaje.get("tipo").and_then(|v| v.as_str())? {
            "raton" => {
                let x = numero(mensaje, "x", 0).min(65535) as u16;
                let y = numero(mensaje, "y", 0).min(65535) as u16;
                let mut ops = vec![Operation::MouseMove(MousePosition { x, y })];
                if let Some(boton) = mensaje.get("boton").and_then(|v| v.as_u64()) {
                    if let Some(boton) = MouseButton::from_web_button(boton as u8) {
                        let pulsado = mensaje
                            .get("pulsado")
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false);
                        ops.push(if pulsado {
                            Operation::MouseButtonPressed(boton)
                        } else {
                            Operation::MouseButtonReleased(boton)
                        });
                    }
                }
                Some(ops)
            }
            "rueda" => {
                let delta = mensaje
                    .get("delta_y")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(0)
                    .clamp(-1200, 1200) as i16;
                Some(vec![Operation::WheelRotations(WheelRotations {
                    is_vertical: true,
                    rotation_units: -delta,
                })])
            }
            "tecla" => {
                let escaneo = numero(mensaje, "escaneo", 0).min(255) as u8;
                if escaneo == 0 {
                    return None;
                }
                let extendido = mensaje
                    .get("extendido")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let pulsada = mensaje
                    .get("pulsada")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let codigo = Scancode::from_u8(extendido, escaneo);
                Some(vec![if pulsada {
                    Operation::KeyPressed(codigo)
                } else {
                    Operation::KeyReleased(codigo)
                }])
            }
            _ => None,
        }
    }

    /// Sube a TLS contra el RDP local. El certificado de Windows es
    /// autofirmado: no se puede validar contra una CA, así que se
    /// acepta pero su huella SHA-256 se enseña en la web. La
    /// conexión es a 127.0.0.1, dentro de la propia máquina.
    fn subir_tls(flujo: TcpStream) -> Result<(FlujoTls, Vec<u8>, String), String> {
        // Proveedor explícito (ring), como en el diagnóstico HTTPS:
        // con builder() a secas, rustls entra en panic porque en el
        // binario conviven las features ring y aws-lc-rs (esta última
        // la arrastran sspi/reqwest) y no puede elegir proveedor por
        // defecto. Ese panic era el «se interrumpió» al conectar.
        let mut config = rustls::ClientConfig::builder_with_provider(std::sync::Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .map_err(|_| {
            "No se pudo establecer la conexión segura con Escritorio remoto.".to_string()
        })?
        .dangerous()
            .with_custom_certificate_verifier(std::sync::Arc::new(
                verificador::SinVerificacionCa,
            ))
            .with_no_client_auth();
        config.resumption = rustls::client::Resumption::disabled();
        let nombre = rustls::pki_types::ServerName::try_from("localhost")
            .map_err(|_| "No se pudo establecer la conexión segura con Escritorio remoto.".to_string())?;
        let conexion = rustls::ClientConnection::new(std::sync::Arc::new(config), nombre)
            .map_err(|_| "No se pudo establecer la conexión segura con Escritorio remoto.".to_string())?;
        let mut flujo_tls = rustls::StreamOwned::new(conexion, flujo);
        flujo_tls
            .flush()
            .map_err(|_| "No se pudo establecer la conexión segura con Escritorio remoto.".to_string())?;
        // Leer un byte fuerza a completar el handshake si flush no bastó.
        let certificado = flujo_tls
            .conn
            .peer_certificates()
            .and_then(|certs| certs.first())
            .ok_or("No se pudo establecer la conexión segura con Escritorio remoto.")?
            .to_vec();
        use sha2::Digest as _;
        let huella = sha2::Sha256::digest(&certificado)
            .iter()
            .map(|b| format!("{b:02X}"))
            .collect::<Vec<_>>()
            .join(":");
        let clave_publica = extraer_clave_publica(&certificado)?;
        Ok((flujo_tls, clave_publica, huella))
    }

    fn extraer_clave_publica(certificado: &[u8]) -> Result<Vec<u8>, String> {
        use x509_cert::der::Decode as _;
        let cert = x509_cert::Certificate::from_der(certificado)
            .map_err(|_| "No se pudo establecer la conexión segura con Escritorio remoto.".to_string())?;
        cert.tbs_certificate
            .subject_public_key_info
            .subject_public_key
            .as_bytes()
            .map(|b| b.to_vec())
            .ok_or_else(|| "No se pudo establecer la conexión segura con Escritorio remoto.".to_string())
    }

    mod verificador {
        use rustls::client::danger::{
            HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier,
        };
        use rustls::{pki_types, DigitallySignedStruct, Error, SignatureScheme};

        #[derive(Debug)]
        pub struct SinVerificacionCa;

        impl ServerCertVerifier for SinVerificacionCa {
            fn verify_server_cert(
                &self,
                _cert: &pki_types::CertificateDer<'_>,
                _intermedios: &[pki_types::CertificateDer<'_>],
                _nombre: &pki_types::ServerName<'_>,
                _ocsp: &[u8],
                _ahora: pki_types::UnixTime,
            ) -> Result<ServerCertVerified, Error> {
                Ok(ServerCertVerified::assertion())
            }
            fn verify_tls12_signature(
                &self,
                _mensaje: &[u8],
                _cert: &pki_types::CertificateDer<'_>,
                _firma: &DigitallySignedStruct,
            ) -> Result<HandshakeSignatureValid, Error> {
                Ok(HandshakeSignatureValid::assertion())
            }
            fn verify_tls13_signature(
                &self,
                _mensaje: &[u8],
                _cert: &pki_types::CertificateDer<'_>,
                _firma: &DigitallySignedStruct,
            ) -> Result<HandshakeSignatureValid, Error> {
                Ok(HandshakeSignatureValid::assertion())
            }
            fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
                vec![
                    SignatureScheme::RSA_PKCS1_SHA256,
                    SignatureScheme::RSA_PKCS1_SHA384,
                    SignatureScheme::RSA_PKCS1_SHA512,
                    SignatureScheme::ECDSA_NISTP256_SHA256,
                    SignatureScheme::ECDSA_NISTP384_SHA384,
                    SignatureScheme::ECDSA_NISTP521_SHA512,
                    SignatureScheme::RSA_PSS_SHA256,
                    SignatureScheme::RSA_PSS_SHA384,
                    SignatureScheme::RSA_PSS_SHA512,
                    SignatureScheme::ED25519,
                ]
            }
        }
    }

    // Read se usa en el handshake TLS a través de StreamOwned.
    #[allow(dead_code)]
    fn _usa_read(flujo: &mut FlujoTls) {
        let mut buf = [0u8; 1];
        let _ = flujo.read(&mut buf);
    }

    #[cfg(test)]
    mod pruebas_rdp {
        use super::*;

        #[test]
        fn trama_completa_viaja_en_bandas_bajo_el_limite() {
            // Una foto de login apenas comprime con gzip: una sola
            // trama superaría los 2 MB del centro tras el doble
            // base64 y se descartaría. Las bandas se cortan por
            // tamaño sin comprimir, así que el contenido da igual.
            let imagen = DecodedImage::new(PixelFormat::RgbA32, 1920, 1080);
            let rect = InclusiveRectangle {
                left: 0,
                top: 0,
                right: 1919,
                bottom: 1079,
            };
            let mensajes = mensajes_imagen(&imagen, &rect);
            assert!(mensajes.len() > 1);
            let mut y = 0;
            for mensaje in &mensajes {
                assert_eq!(mensaje["y"].as_u64().unwrap(), y);
                y += mensaje["alto"].as_u64().unwrap();
                // RGBA por banda bajo el tope: ni sin comprimir
                // superaría el límite tras el doble base64.
                let rgba = mensaje["ancho"].as_u64().unwrap()
                    * mensaje["alto"].as_u64().unwrap()
                    * 4;
                assert!(rgba <= MAX_RGBA_POR_BANDA as u64);
                assert!(rgba * 16 / 9 < 2 * 1024 * 1024);
            }
            assert_eq!(y, 1080);
        }
    }
}

#[cfg(test)]
mod pruebas {
    use super::*;

    #[test]
    fn canal_cifra_y_descifra_sin_replay() {
        // Dos extremos con el mismo secreto compartido derivado.
        let secreto_a = p256::ecdh::EphemeralSecret::random(&mut rand_core::OsRng);
        let secreto_b = p256::ecdh::EphemeralSecret::random(&mut rand_core::OsRng);
        let compartido_a = secreto_a.diffie_hellman(&secreto_b.public_key());
        let compartido_b = secreto_b.diffie_hellman(&secreto_a.public_key());
        let mut agente = Canal::nuevo(compartido_a.raw_secret_bytes(), "sesion-1");
        let mut navegador = Canal::nuevo(compartido_b.raw_secret_bytes(), "sesion-1");

        // Agente -> navegador (dirección 1): el navegador descifra
        // con la misma construcción pero nonce de dirección 1; aquí
        // se comprueba el cifrado del agente descifrando a mano con
        // un canal espejo que acepta dirección 1.
        let cifrado = agente.cifrar(&json!({"tipo": "salida", "datos": "aG9sYQ=="})).unwrap();
        assert!(!cifrado.contains("salida"));
        // El propio canal rechaza su dirección (anti-reflexión).
        assert!(navegador.descifrar(&cifrado).is_none());

        // Navegador -> agente: se simula cifrando con dirección 0.
        let sim = Canal::nuevo(compartido_b.raw_secret_bytes(), "sesion-1");
        let mensaje = json!({"tipo": "credenciales", "usuario": "david"});
        let claro = serde_json::to_vec(&mensaje).unwrap();
        let mut nonce = [0u8; 12];
        nonce[4..].copy_from_slice(&0u64.to_be_bytes());
        let ct = sim.cifrador.encrypt(
            Nonce::from_slice(&nonce),
            Payload { msg: &claro, aad: b"sesion-1" },
        ).unwrap();
        let mut paquete = nonce.to_vec();
        paquete.extend_from_slice(&ct);
        let texto = b64(&paquete);
        assert_eq!(agente.descifrar(&texto), Some(mensaje));
        // Replay del mismo contador: rechazado.
        assert!(agente.descifrar(&texto).is_none());
        let _ = sim;
    }

    #[test]
    fn otra_sesion_no_descifra() {
        let mut a = Canal::nuevo(&[7u8; 32], "sesion-1");
        let mut b = Canal::nuevo(&[7u8; 32], "sesion-2");
        let cifrado = a.cifrar(&json!({"tipo": "salida"})).unwrap();
        assert!(b.descifrar(&cifrado).is_none());
    }
    /// SSH real contra un servidor russh local: huella primero,
    /// credenciales después, shell con eco.
    #[cfg(unix)]
    #[tokio::test]
    async fn ssh_contra_servidor_real() {
        use russh::server::{Auth, Msg, Server as _, Session};
        use russh::{Channel, ChannelId};
        use std::sync::Arc;

        #[derive(Clone)]
        struct ServidorPrueba;
        impl russh::server::Server for ServidorPrueba {
            type Handler = Self;
            fn new_client(&mut self, _: Option<std::net::SocketAddr>) -> Self {
                self.clone()
            }
        }
        impl russh::server::Handler for ServidorPrueba {
            type Error = russh::Error;
            async fn auth_password(
                &mut self,
                usuario: &str,
                password: &str,
            ) -> Result<Auth, Self::Error> {
                if usuario == "david" && password == "secreto" {
                    Ok(Auth::Accept)
                } else {
                    Ok(Auth::reject())
                }
            }
            async fn channel_open_session(
                &mut self,
                _canal: Channel<Msg>,
                _sesion: &mut Session,
            ) -> Result<bool, Self::Error> {
                Ok(true)
            }
            async fn pty_request(
                &mut self,
                canal: ChannelId,
                _term: &str,
                _col: u32,
                _fil: u32,
                _px: u32,
                _py: u32,
                _modos: &[(russh::Pty, u32)],
                sesion: &mut Session,
            ) -> Result<(), Self::Error> {
                sesion.channel_success(canal);
                Ok(())
            }
            async fn shell_request(
                &mut self,
                canal: ChannelId,
                sesion: &mut Session,
            ) -> Result<(), Self::Error> {
                sesion.channel_success(canal);
                let _ = sesion.data(canal, russh::CryptoVec::from_slice(b"hola$ "));
                Ok(())
            }
            async fn data(
                &mut self,
                canal: ChannelId,
                datos: &[u8],
                sesion: &mut Session,
            ) -> Result<(), Self::Error> {
                let _ = sesion.data(canal, russh::CryptoVec::from_slice(datos));
                Ok(())
            }
        }

        let config = Arc::new(russh::server::Config {
            auth_rejection_time: std::time::Duration::from_millis(10),
            auth_rejection_time_initial: Some(std::time::Duration::ZERO),
            keys: vec![russh::keys::PrivateKey::random(
                &mut rand_core::OsRng,
                russh::keys::Algorithm::Ed25519,
            )
            .unwrap()],
            ..Default::default()
        });
        let socket = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let puerto = socket.local_addr().unwrap().port();
        let servidor: &'static mut ServidorPrueba =
            Box::leak(Box::new(ServidorPrueba));
        let socket: &'static tokio::net::TcpListener = Box::leak(Box::new(socket));
        let corriendo = servidor.run_on_socket(config, socket);
        let handle = corriendo.handle();
        tokio::spawn(async move {
            let _ = corriendo.await;
        });

        let (tx, mut rx_salida_cruda) = mpsc::unbounded_channel::<Value>();
        let (tx_entrada, rx_entrada) = mpsc::unbounded_channel::<Value>();
        // Canal cifrado ya establecido entre "navegador" y agente.
        let secreto_navegador =
            p256::ecdh::EphemeralSecret::random(&mut rand_core::OsRng);
        let secreto_agente =
            p256::ecdh::EphemeralSecret::random(&mut rand_core::OsRng);
        let compartido_navegador =
            secreto_navegador.diffie_hellman(&secreto_agente.public_key());
        let compartido_agente =
            secreto_agente.diffie_hellman(&secreto_navegador.public_key());
        let mut canal_navegador = super::Canal::nuevo(
            compartido_navegador.raw_secret_bytes(),
            "sesion-prueba",
        );
        // El Canal del agente cifra con dirección 1; el del
        // navegador descifra dirección 0 en su descifrar(), así que
        // para la prueba se descifra a mano con la misma clave.
        let emisor = super::Emisor {
            salida: tx,
            sesion_id: "sesion-prueba".to_string(),
            canal: std::sync::Arc::new(std::sync::Mutex::new(Some(
                super::Canal::nuevo(
                    compartido_agente.raw_secret_bytes(),
                    "sesion-prueba",
                ),
            ))),
        };
        let sesion = tokio::spawn(async move {
            super::ssh::sesion_ssh_en(rx_entrada, &emisor, puerto).await
        });
        // Descifra los sobres del agente como haría el navegador.
        let (tx_claro, mut rx_salida) = mpsc::unbounded_channel::<Value>();
        tokio::spawn(async move {
            while let Some(mensaje) = rx_salida_cruda.recv().await {
                if mensaje["accion"] == "datos" {
                    if let Some(claro) = canal_navegador
                        .descifrar_como_navegador(mensaje["datos"].as_str().unwrap())
                    {
                        let _ = tx_claro.send(claro);
                    }
                }
            }
        });

        // 1) Huella antes que credenciales.
        let huella = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            rx_salida.recv(),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(huella["tipo"], "huella_ssh");
        assert!(huella["huella"].as_str().unwrap().starts_with("SHA256:"));

        // 2) Credenciales y shell.
        tx_entrada
            .send(json!({
                "tipo": "credenciales", "usuario": "david",
                "password": "secreto", "columnas": 100, "filas": 30
            }))
            .unwrap();
        let mut texto = String::new();
        let limite = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !texto.contains("hola$") && std::time::Instant::now() < limite {
            if let Ok(Some(mensaje)) = tokio::time::timeout(
                std::time::Duration::from_secs(2),
                rx_salida.recv(),
            )
            .await
            {
                if mensaje["tipo"] == "salida" {
                    use base64::Engine;
                    let datos = base64::engine::general_purpose::STANDARD
                        .decode(mensaje["datos"].as_str().unwrap())
                        .unwrap();
                    texto.push_str(&String::from_utf8_lossy(&datos));
                }
            }
        }
        assert!(texto.contains("hola$"), "salida recibida: {texto}");

        // 3) Entrada con eco.
        use base64::Engine;
        tx_entrada
            .send(json!({
                "tipo": "entrada",
                "datos": base64::engine::general_purpose::STANDARD.encode("ls\n")
            }))
            .unwrap();
        let mut eco = String::new();
        let limite = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !eco.contains("ls") && std::time::Instant::now() < limite {
            if let Ok(Some(mensaje)) = tokio::time::timeout(
                std::time::Duration::from_secs(2),
                rx_salida.recv(),
            )
            .await
            {
                if mensaje["tipo"] == "salida" {
                    let datos = base64::engine::general_purpose::STANDARD
                        .decode(mensaje["datos"].as_str().unwrap())
                        .unwrap();
                    eco.push_str(&String::from_utf8_lossy(&datos));
                }
            }
        }
        assert!(eco.contains("ls"), "eco recibido: {eco}");

        tx_entrada.send(json!({ "tipo": "cerrar" })).unwrap();
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), sesion).await;
        handle.shutdown("fin de prueba".into());
    }

}
