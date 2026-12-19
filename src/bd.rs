// Recursos de conexión a bases de datos (tasks probar_conexion_bd,
// guardar_recurso_bd, listar_recursos_bd, borrar_recurso_bd,
// listar_tablas_bd, consultar_tabla_bd y esquema_bd).
//
// Las credenciales viven SOLO en el SQLite local del agente (tabla
// recursos_bd): el centro las manda una vez en el task de guardado y
// nunca las recibe de vuelta (listar_recursos_bd no devuelve usuario
// ni contraseña). Nada de esto se escribe en los logs.
//
// Drivers puros en Rust para que el mismo código compile en Linux y
// en Windows (mingw): postgres (síncrono), mysql (síncrono, backend
// de compresión en Rust), tiberius 0.12 con rustls/ring para SQL
// Server (la 0.13 arrastra aws-lc-rs, que no compila bien con mingw)
// y rusqlite para SQLite. La interfaz de tasks no lleva opciones de
// TLS: PostgreSQL y MySQL conectan sin TLS (pensado para la red local
// del servidor monitorizado) y SQL Server cifra con certificado
// autofirmado aceptado (TrustServerCertificate), que es lo habitual
// en instalaciones locales.
use serde_json::{json, Value};
use std::time::Duration;

const TIMEOUT_TOTAL: Duration = Duration::from_secs(8);
const TIMEOUT_CONEXION: Duration = Duration::from_secs(5);
/// Filas por página en consultar_tabla_bd (fijo, lo fija el agente).
const POR_PAGINA: u64 = 100;
/// Límites de esquema_bd: se pide una fila más que el límite en cada
/// consulta de catálogo y, si se supera, se responde un error claro
/// en vez de devolver un esquema truncado en silencio.
const MAX_TABLAS_ESQUEMA: usize = 2_000;
const MAX_COLUMNAS_ESQUEMA: usize = 50_000;
const MAX_RELACIONES_ESQUEMA: usize = 20_000;

/// Conexión tal como llega en el task. Todos los campos son
/// opcionales en el JSON; la validación de qué hace falta para cada
/// tipo se hace aquí, con errores claros.
#[derive(Clone, Default)]
pub struct ConexionBd {
    pub tipo: String,
    pub nombre: String,
    pub host: String,
    pub puerto: Option<u16>,
    pub usuario: String,
    pub contrasena: String,
    pub base_datos: String,
    pub ruta: String,
}

fn texto(v: &Value, clave: &str) -> String {
    v.get(clave).and_then(|x| x.as_str()).unwrap_or("").trim().to_string()
}

impl ConexionBd {
    pub fn desde_json(v: &Value) -> Result<Self, String> {
        let tipo_bruto = texto(v, "tipo").to_lowercase();
        let tipo = match tipo_bruto.as_str() {
            "postgresql" | "postgres" => "postgresql",
            "mysql" | "mariadb" => "mysql",
            "sqlserver" | "mssql" | "sql_server" => "sqlserver",
            "sqlite" => "sqlite",
            "" => return Err("falta el tipo de base de datos".into()),
            otro => return Err(format!("tipo de base de datos no soportado: {otro}")),
        }.to_string();
        // Puerto como número o como texto, según lo mande el centro.
        let puerto = match v.get("puerto") {
            None | Some(Value::Null) => None,
            Some(Value::Number(n)) => match n.as_u64() {
                Some(0) => None,
                Some(p) if p <= 65535 => Some(p as u16),
                _ => return Err("puerto no válido".into()),
            },
            Some(Value::String(s)) => {
                let s = s.trim();
                if s.is_empty() { None }
                else {
                    match s.parse::<u16>() {
                        Ok(0) => None,
                        Ok(p) => Some(p),
                        Err(_) => return Err("puerto no válido".into()),
                    }
                }
            }
            Some(_) => return Err("puerto no válido".into()),
        };
        Ok(ConexionBd {
            tipo,
            nombre: texto(v, "nombre"),
            host: texto(v, "host"),
            puerto,
            usuario: texto(v, "usuario"),
            // La contraseña no se recorta: puede llevar espacios.
            contrasena: v.get("contrasena").and_then(|x| x.as_str())
                .unwrap_or("").to_string(),
            base_datos: texto(v, "base_datos"),
            ruta: texto(v, "ruta"),
        })
    }

    pub fn puerto_efectivo(&self) -> Option<u16> {
        self.puerto.or(match self.tipo.as_str() {
            "postgresql" => Some(5432),
            "mysql" => Some(3306),
            "sqlserver" => Some(1433),
            _ => None,
        })
    }

    fn validar(&self) -> Result<(), String> {
        if self.tipo == "sqlite" {
            if self.ruta.is_empty() {
                return Err("falta la ruta del fichero SQLite".into());
            }
            return Ok(());
        }
        if self.host.is_empty() {
            return Err("falta el host de la base de datos".into());
        }
        if self.usuario.is_empty() {
            return Err("falta el usuario de la base de datos".into());
        }
        Ok(())
    }
}

/// Quita la contraseña de cualquier mensaje de error antes de
/// devolverlo o registrarlo, y recorta mensajes desmedidos.
fn limpiar_error(error: String, contrasena: &str) -> String {
    let mut limpio = error;
    if !contrasena.is_empty() {
        limpio = limpio.replace(contrasena, "***");
    }
    let limpio = limpio.trim().to_string();
    if limpio.chars().count() > 500 {
        format!("{}…", limpio.chars().take(500).collect::<String>())
    } else if limpio.is_empty() {
        "error de conexión sin detalle".into()
    } else {
        limpio
    }
}

fn resultado_ok(bases_datos: Vec<String>) -> Value {
    json!({ "ok": true, "bases_datos": bases_datos })
}

fn resultado_error(error: String, contrasena: &str) -> Value {
    json!({ "ok": false, "bases_datos": [],
            "error": limpiar_error(error, contrasena) })
}

// ---------- Prueba de conexión por tipo ----------

fn conectar_postgresql(c: &ConexionBd) -> Result<postgres::Client, String> {
    let mut config = postgres::Config::new();
    config.host(&c.host)
        .port(c.puerto_efectivo().unwrap_or(5432))
        .user(&c.usuario)
        .password(&c.contrasena)
        .dbname(if c.base_datos.is_empty() { "postgres" } else { &c.base_datos })
        .application_name("farant-agent")
        .connect_timeout(TIMEOUT_CONEXION)
        // Solo lectura y con límite de tiempo por sentencia: el
        // agente nunca escribe en la base de datos del cliente.
        .options("-c statement_timeout=5000 -c default_transaction_read_only=on");
    config.connect(postgres::NoTls).map_err(|e| error_postgres(&e))
}

fn probar_postgresql(c: &ConexionBd) -> Result<Vec<String>, String> {
    let mut cliente = conectar_postgresql(c)?;
    let filas = cliente.query(
        "SELECT datname FROM pg_database WHERE datistemplate = false ORDER BY datname",
        &[],
    ).map_err(|e| error_postgres(&e))?;
    Ok(filas.iter().map(|f| f.get::<_, String>(0)).collect())
}

fn error_postgres(e: &postgres::Error) -> String {
    if let Some(db) = e.as_db_error() {
        // Mensaje del servidor (p. ej. password authentication failed),
        // sin el detalle, que podría repetir datos de la conexión.
        format!("PostgreSQL: {}", db.message())
    } else {
        format!("PostgreSQL: {e}")
    }
}

fn conectar_mysql(c: &ConexionBd) -> Result<mysql::Conn, String> {
    let mut builder = mysql::OptsBuilder::new()
        .ip_or_hostname(Some(c.host.clone()))
        .tcp_port(c.puerto_efectivo().unwrap_or(3306))
        .user(Some(c.usuario.clone()))
        .pass(Some(c.contrasena.clone()))
        // TCP siempre: por socket local se ignorarían host y puerto.
        .prefer_socket(false)
        .tcp_connect_timeout(Some(TIMEOUT_CONEXION))
        .read_timeout(Some(TIMEOUT_CONEXION))
        .write_timeout(Some(TIMEOUT_CONEXION));
    if !c.base_datos.is_empty() {
        builder = builder.db_name(Some(c.base_datos.clone()));
    }
    let mut conn = mysql::Conn::new(builder)
        .map_err(|e| format!("MySQL: {e}"))?;
    // Límite de tiempo por sentencia, según el motor: MySQL usa
    // MAX_EXECUTION_TIME (ms) y MariaDB max_statement_time (s).
    // Se intentan los dos y se ignora el que no exista.
    use mysql::prelude::Queryable;
    let _ = conn.query_drop("SET SESSION MAX_EXECUTION_TIME=5000");
    let _ = conn.query_drop("SET SESSION max_statement_time=5");
    Ok(conn)
}

fn probar_mysql(c: &ConexionBd) -> Result<Vec<String>, String> {
    use mysql::prelude::Queryable;
    let mut conn = conectar_mysql(c)?;
    let bases: Vec<String> = conn.query("SHOW DATABASES")
        .map_err(|e| format!("MySQL: {e}"))?;
    Ok(bases)
}

type ClienteSqlServer =
    tiberius::Client<tokio_util::compat::Compat<tokio::net::TcpStream>>;

async fn conectar_sqlserver(c: &ConexionBd) -> Result<ClienteSqlServer, String> {
    use tokio_util::compat::TokioAsyncWriteCompatExt;
    let mut config = tiberius::Config::new();
    config.host(&c.host);
    config.port(c.puerto_efectivo().unwrap_or(1433));
    if !c.base_datos.is_empty() {
        config.database(&c.base_datos);
    }
    config.authentication(tiberius::AuthMethod::sql_server(&c.usuario, &c.contrasena));
    // Cifrado siempre, aceptando el certificado autofirmado típico de
    // un SQL Server local (TrustServerCertificate).
    config.encryption(tiberius::EncryptionLevel::Required);
    config.trust_cert();
    let tcp = tokio::time::timeout(
        TIMEOUT_CONEXION,
        tokio::net::TcpStream::connect(config.get_addr()),
    ).await
        .map_err(|_| "SQL Server: tiempo de conexión agotado".to_string())?
        .map_err(|e| format!("SQL Server: no se pudo conectar: {e}"))?;
    let _ = tcp.set_nodelay(true);
    let mut cliente = tiberius::Client::connect(config, tcp.compat_write()).await
        .map_err(|e| format!("SQL Server: {e}"))?;
    // No esperar bloqueos más de 5 s (el timeout total del task
    // cubre el resto).
    let _ = cliente.execute("SET LOCK_TIMEOUT 5000", &[]).await;
    Ok(cliente)
}

/// Consulta de solo lectura en SQL Server con parámetros @P1, @P2…
async fn consultar_sqlserver(
    cliente: &mut ClienteSqlServer,
    sql: &str,
    parametros: &[&dyn tiberius::ToSql],
) -> Result<Vec<tiberius::Row>, String> {
    let flujo = cliente.query(sql, parametros).await
        .map_err(|e| format!("SQL Server: {e}"))?;
    flujo.into_first_result().await
        .map_err(|e| format!("SQL Server: {e}"))
}

async fn probar_sqlserver(c: &ConexionBd) -> Result<Vec<String>, String> {
    let mut cliente = conectar_sqlserver(c).await?;
    let filas = consultar_sqlserver(
        &mut cliente, "SELECT name FROM sys.databases ORDER BY name", &[],
    ).await?;
    let mut bases = Vec::new();
    for fila in filas {
        if let Some(nombre) = fila.get::<&str, _>(0) {
            bases.push(nombre.to_string());
        }
    }
    Ok(bases)
}

fn abrir_sqlite(c: &ConexionBd) -> Result<rusqlite::Connection, String> {
    use rusqlite::OpenFlags;
    let ruta = std::path::Path::new(&c.ruta);
    if !ruta.is_file() {
        return Err(format!("SQLite: no existe el fichero {}", c.ruta));
    }
    // Solo lectura: ni probar ni consultar deben crear ni modificar
    // el fichero del cliente.
    let bd = rusqlite::Connection::open_with_flags(
        ruta,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    ).map_err(|e| format!("SQLite: {e}"))?;
    bd.busy_timeout(TIMEOUT_CONEXION)
        .map_err(|e| format!("SQLite: {e}"))?;
    Ok(bd)
}

fn probar_sqlite(c: &ConexionBd) -> Result<Vec<String>, String> {
    let bd = abrir_sqlite(c)?;
    // Tocar el esquema obliga a leer la cabecera: un fichero que no es
    // una base de datos SQLite da error aquí, no al abrir.
    bd.query_row("SELECT count(*) FROM sqlite_master", [], |f| f.get::<_, i64>(0))
        .map_err(|e| format!("SQLite: {e}"))?;
    Ok(Vec::new())
}

/// Task probar_conexion_bd: conecta de verdad y lista las bases de
/// datos. Timeout total corto; el resultado nunca lleva la contraseña.
pub async fn probar_conexion(conexion_json: &Value) -> Value {
    let conexion = match ConexionBd::desde_json(conexion_json)
        .and_then(|c| c.validar().map(|_| c)) {
        Ok(c) => c,
        Err(e) => return resultado_error(e, ""),
    };
    let contrasena = conexion.contrasena.clone();
    let tipo = conexion.tipo.clone();
    let trabajo = async move {
        match conexion.tipo.as_str() {
            "sqlserver" => probar_sqlserver(&conexion).await,
            _ => {
                // Drivers síncronos: fuera del runtime async para no
                // bloquear el bucle de métricas.
                let c = conexion.clone();
                match tokio::task::spawn_blocking(move || match c.tipo.as_str() {
                    "postgresql" => probar_postgresql(&c),
                    "mysql" => probar_mysql(&c),
                    _ => probar_sqlite(&c),
                }).await {
                    Ok(r) => r,
                    Err(e) => Err(format!("error interno probando la conexión: {e}")),
                }
            }
        }
    };
    match tokio::time::timeout(TIMEOUT_TOTAL, trabajo).await {
        Ok(Ok(bases)) => {
            println!("Task probar_conexion_bd ({tipo}): conexión correcta, {} bases de datos.",
                     bases.len());
            resultado_ok(bases)
        }
        Ok(Err(e)) => {
            eprintln!("Task probar_conexion_bd ({tipo}): falló la conexión.");
            resultado_error(e, &contrasena)
        }
        Err(_) => {
            eprintln!("Task probar_conexion_bd ({tipo}): tiempo agotado.");
            resultado_error(
                "tiempo de espera agotado probando la conexión (8 s)".into(),
                &contrasena)
        }
    }
}

// ---------- Recursos guardados en el SQLite local ----------

pub fn asegurar_tabla_recursos(bd: &rusqlite::Connection) -> Result<(), String> {
    bd.execute_batch(
        "CREATE TABLE IF NOT EXISTS recursos_bd (
            id TEXT PRIMARY KEY,
            nombre TEXT NOT NULL DEFAULT '',
            tipo TEXT NOT NULL,
            host TEXT NOT NULL DEFAULT '',
            puerto INTEGER,
            usuario TEXT NOT NULL DEFAULT '',
            contrasena TEXT NOT NULL DEFAULT '',
            base_datos TEXT NOT NULL DEFAULT '',
            ruta TEXT NOT NULL DEFAULT '',
            creado_en TEXT NOT NULL,
            actualizado_en TEXT NOT NULL
        );",
    ).map_err(|e| format!("no se pudo crear la tabla de recursos: {e}"))
}

fn uuid_valido(id: &str) -> bool {
    // UUID canónico 8-4-4-4-12 en hexadecimal.
    let partes: Vec<&str> = id.split('-').collect();
    partes.len() == 5
        && [8, 4, 4, 4, 12].iter().zip(&partes)
            .all(|(n, p)| p.len() == *n && p.chars().all(|c| c.is_ascii_hexdigit()))
}

/// Task guardar_recurso_bd: guarda (o actualiza) el recurso SOLO en
/// el SQLite local del agente, credenciales incluidas.
pub fn guardar_recurso(bd: &rusqlite::Connection, comando: &Value) -> Value {
    let recurso_id = texto(comando, "recurso_id");
    if !uuid_valido(&recurso_id) {
        return json!({ "ok": false, "error": "recurso_id no es un UUID válido" });
    }
    let conexion_json = comando.get("conexion").cloned().unwrap_or(Value::Null);
    let conexion = match ConexionBd::desde_json(&conexion_json)
        .and_then(|c| c.validar().map(|_| c)) {
        Ok(c) => c,
        Err(e) => return json!({ "ok": false, "error": e }),
    };
    if let Err(e) = asegurar_tabla_recursos(bd) {
        return json!({ "ok": false, "error": e });
    }
    let nombre = if !conexion.nombre.is_empty() {
        conexion.nombre.clone()
    } else if !conexion.base_datos.is_empty() {
        conexion.base_datos.clone()
    } else if conexion.tipo == "sqlite" {
        conexion.ruta.clone()
    } else {
        conexion.host.clone()
    };
    let ahora = chrono::Utc::now().to_rfc3339();
    let resultado = bd.execute(
        "INSERT INTO recursos_bd
            (id, nombre, tipo, host, puerto, usuario, contrasena,
             base_datos, ruta, creado_en, actualizado_en)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?10)
         ON CONFLICT(id) DO UPDATE SET
            nombre=excluded.nombre, tipo=excluded.tipo, host=excluded.host,
            puerto=excluded.puerto, usuario=excluded.usuario,
            contrasena=excluded.contrasena, base_datos=excluded.base_datos,
            ruta=excluded.ruta, actualizado_en=excluded.actualizado_en",
        rusqlite::params![
            recurso_id, nombre, conexion.tipo, conexion.host,
            conexion.puerto_efectivo(), conexion.usuario, conexion.contrasena,
            conexion.base_datos, conexion.ruta, ahora,
        ],
    );
    match resultado {
        Ok(_) => {
            println!("Recurso de base de datos {recurso_id} ({}) guardado en el agente.",
                     conexion.tipo);
            json!({ "ok": true })
        }
        Err(e) => json!({ "ok": false,
            "error": limpiar_error(format!("no se pudo guardar el recurso: {e}"),
                                   &conexion.contrasena) }),
    }
}

/// Task listar_recursos_bd: recursos guardados, SIN usuario ni
/// contraseña (las credenciales no salen del agente).
pub fn listar_recursos(bd: &rusqlite::Connection) -> Value {
    if let Err(e) = asegurar_tabla_recursos(bd) {
        return json!({ "ok": false, "error": e });
    }
    let mut stmt = match bd.prepare(
        "SELECT id, nombre, tipo, base_datos, host, puerto
         FROM recursos_bd ORDER BY nombre, id") {
        Ok(s) => s,
        Err(e) => return json!({ "ok": false, "error": format!("{e}") }),
    };
    let filas = stmt.query_map([], |f| {
        Ok(json!({
            "id": f.get::<_, String>(0)?,
            "nombre": f.get::<_, String>(1)?,
            "tipo": f.get::<_, String>(2)?,
            "base_datos": f.get::<_, String>(3)?,
            "host": f.get::<_, String>(4)?,
            "puerto": f.get::<_, Option<u16>>(5)?,
        }))
    });
    match filas {
        Ok(it) => {
            let recursos: Vec<Value> = it.filter_map(|r| r.ok()).collect();
            json!({ "ok": true, "recursos": recursos })
        }
        Err(e) => json!({ "ok": false, "error": format!("{e}") }),
    }
}

/// Task borrar_recurso_bd: elimina el recurso (credenciales
/// incluidas) del SQLite local. Idempotente: si ya no existe,
/// responde ok para que el centro pueda borrar su metadato.
pub fn borrar_recurso(bd: &rusqlite::Connection, comando: &Value) -> Value {
    let recurso_id = texto(comando, "recurso_id");
    if !uuid_valido(&recurso_id) {
        return json!({ "ok": false, "error": "recurso_id no es un UUID válido" });
    }
    if let Err(e) = asegurar_tabla_recursos(bd) {
        return json!({ "ok": false, "error": e });
    }
    match bd.execute("DELETE FROM recursos_bd WHERE id=?1", rusqlite::params![recurso_id]) {
        Ok(_) => {
            println!("Recurso de base de datos {recurso_id} borrado en el agente.");
            json!({ "ok": true })
        }
        Err(e) => json!({ "ok": false,
            "error": format!("no se pudo borrar el recurso: {e}") }),
    }
}

// ---------- Listar tablas, consultar una tabla y esquema completo ----------
//
// Tasks listar_tablas_bd {recurso_id}, consultar_tabla_bd
// {recurso_id, tabla, esquema, pagina, orden_columna,
// orden_direccion} y esquema_bd {recurso_id}. La conexión se carga
// del recurso guardado en el SQLite local (las credenciales nunca
// viajan en estos tasks ni en las respuestas).
//
// esquema_bd devuelve, en una sola respuesta, las mismas tablas y
// vistas que listar_tablas_bd con todas sus columnas (tipo, nullable
// y clave primaria) y las relaciones de clave foránea reales (una
// fila por par de columnas en las compuestas), leídas de los
// catálogos de cada motor. El esquema va como null en SQLite (no
// tiene esquemas) y el nombre de la relación como null en SQLite
// (sus claves foráneas no tienen nombre); en MySQL/MariaDB el
// esquema es la base de datos, igual que en listar_tablas_bd.
//
// Seguridad: tabla y columna de orden se validan contra el catálogo
// real de la base de datos (information_schema / sys / sqlite_master)
// y solo entonces se citan como identificadores según el dialecto;
// la dirección es asc/desc y LIMIT/OFFSET son enteros validados.
// Nunca se interpola texto libre del task en el SQL. Todo es SELECT
// (PostgreSQL además abre la sesión en solo lectura y SQLite abre el
// fichero en solo lectura), con los mismos timeouts que la prueba de
// conexión y errores sin contraseña (limpiar_error).

#[derive(Clone)]
struct TablaBd {
    nombre: String,
    esquema: String,
    /// "tabla" o "vista" (para esquema_bd; listar_tablas_bd no lo
    /// devuelve).
    tipo: String,
}

/// "tabla"/"vista" a partir del tipo que da cada catálogo
/// (BASE TABLE/VIEW, U/V, table/view).
fn tipo_tabla(tipo_catalogo: &str) -> String {
    // En SQL Server sys.objects.type es char(2): «U » / «V ».
    match tipo_catalogo.trim() {
        "VIEW" | "V" | "view" => "vista".to_string(),
        _ => "tabla".to_string(),
    }
}

struct ColumnaEsquema {
    nombre: String,
    tipo: String,
    nullable: bool,
    clave_primaria: bool,
}

struct TablaEsquema {
    nombre: String,
    esquema: Option<String>,
    tipo: String,
    columnas: Vec<ColumnaEsquema>,
}

struct RelacionBd {
    nombre: Option<String>,
    tabla_origen: String,
    esquema_origen: Option<String>,
    columna_origen: String,
    tabla_destino: String,
    esquema_destino: Option<String>,
    columna_destino: String,
}

struct EsquemaBd {
    tablas: Vec<TablaEsquema>,
    relaciones: Vec<RelacionBd>,
}

fn esquema_opcional(esquema: &str) -> Option<String> {
    if esquema.is_empty() { None } else { Some(esquema.to_string()) }
}

fn comprobar_limite(cantidad: usize, maximo: usize, que: &str) -> Result<(), String> {
    if cantidad > maximo {
        Err(format!(
            "el esquema supera el límite de {maximo} {que}; \
             no se devuelve un esquema truncado"))
    } else {
        Ok(())
    }
}

/// Monta el esquema a partir de las tablas del catálogo, las
/// columnas de todas ellas (esquema, tabla, columna, en orden de
/// catálogo) y las relaciones. Una columna o una relación cuyo
/// origen no esté entre las tablas listadas es un error explícito
/// (el esquema pudo cambiar entre consultas), nunca un descarte en
/// silencio; el destino de una relación sí puede quedar fuera de la
/// lista (p. ej. una clave foránea de MySQL a otra base de datos).
fn montar_esquema(
    tablas: Vec<TablaBd>,
    columnas: Vec<(String, String, ColumnaEsquema)>,
    relaciones: Vec<RelacionBd>,
) -> Result<EsquemaBd, String> {
    comprobar_limite(tablas.len(), MAX_TABLAS_ESQUEMA, "tablas/vistas")?;
    comprobar_limite(columnas.len(), MAX_COLUMNAS_ESQUEMA, "columnas")?;
    comprobar_limite(relaciones.len(), MAX_RELACIONES_ESQUEMA, "relaciones")?;
    let mut indice: std::collections::HashMap<(String, String), usize> =
        std::collections::HashMap::with_capacity(tablas.len());
    let mut montadas: Vec<TablaEsquema> = Vec::with_capacity(tablas.len());
    for tabla in tablas {
        let clave = (tabla.esquema.clone(), tabla.nombre.clone());
        if indice.insert(clave, montadas.len()).is_some() {
            return Err(format!(
                "la tabla «{}» aparece dos veces en el catálogo; \
                 el esquema pudo cambiar durante la lectura, reinténtalo",
                tabla.nombre));
        }
        montadas.push(TablaEsquema {
            nombre: tabla.nombre,
            esquema: esquema_opcional(&tabla.esquema),
            tipo: tabla.tipo,
            columnas: Vec::new(),
        });
    }
    for (esquema, tabla, columna) in columnas {
        let Some(&i) = indice.get(&(esquema.clone(), tabla.clone())) else {
            return Err(format!(
                "la columna «{tabla}.{}» pertenece a una tabla no listada; \
                 el esquema pudo cambiar durante la lectura, reinténtalo",
                columna.nombre));
        };
        montadas[i].columnas.push(columna);
    }
    for relacion in &relaciones {
        let esquema = relacion.esquema_origen.clone().unwrap_or_default();
        if !indice.contains_key(&(esquema, relacion.tabla_origen.clone())) {
            return Err(format!(
                "una relación parte de la tabla no listada «{}»; \
                 el esquema pudo cambiar durante la lectura, reinténtalo",
                relacion.tabla_origen));
        }
    }
    Ok(EsquemaBd { tablas: montadas, relaciones })
}

#[derive(Clone)]
struct ColumnaBd {
    nombre: String,
    /// Tipo para mostrar (p. ej. "character varying(255)").
    tipo: String,
    /// Tipo base en minúsculas para decidir conversión y ordenación.
    tipo_base: String,
}

struct ResultadoConsulta {
    columnas: Vec<ColumnaBd>,
    filas: Vec<Vec<Value>>,
    total: u64,
}

/// Parámetros ya validados del task consultar_tabla_bd.
#[derive(Clone)]
pub struct ConsultaTabla {
    tabla: String,
    esquema: String,
    pagina: u64,
    orden_columna: Option<String>,
    orden_direccion: String,
}

/// Texto exacto sin recortar: los nombres de tabla/columna pueden
/// llevar espacios y deben coincidir tal cual con el catálogo.
fn texto_exacto(v: &Value, clave: &str) -> String {
    v.get(clave).and_then(|x| x.as_str()).unwrap_or("").to_string()
}

fn pagina_desde_json(comando: &Value) -> Result<u64, String> {
    let pagina = match comando.get("pagina") {
        None | Some(Value::Null) => 1,
        Some(Value::Number(n)) => n.as_u64()
            .ok_or_else(|| "la página debe ser un entero desde 1".to_string())?,
        Some(Value::String(s)) => s.trim().parse::<u64>()
            .map_err(|_| "la página debe ser un entero desde 1".to_string())?,
        Some(_) => return Err("la página debe ser un entero desde 1".into()),
    };
    if pagina == 0 {
        return Err("la página debe ser un entero desde 1".into());
    }
    if pagina > 1_000_000_000 {
        return Err("la página es demasiado grande".into());
    }
    Ok(pagina)
}

/// Valida los parámetros del task consultar_tabla_bd (sin tocar la
/// base de datos: tabla y columna se validan luego contra el
/// catálogo real).
pub fn consulta_desde_json(comando: &Value) -> Result<ConsultaTabla, String> {
    let tabla = texto_exacto(comando, "tabla");
    if tabla.is_empty() {
        return Err("falta el nombre de la tabla".into());
    }
    let orden_columna = texto_exacto(comando, "orden_columna");
    let direccion = texto(comando, "orden_direccion").to_lowercase();
    let orden_direccion = match direccion.as_str() {
        "" | "asc" => "asc",
        "desc" => "desc",
        _ => return Err("la dirección de ordenación debe ser asc o desc".into()),
    }.to_string();
    Ok(ConsultaTabla {
        tabla,
        esquema: texto_exacto(comando, "esquema"),
        pagina: pagina_desde_json(comando)?,
        orden_columna: if orden_columna.is_empty() { None } else { Some(orden_columna) },
        orden_direccion,
    })
}

/// Carga la conexión guardada de un recurso desde el SQLite local.
/// Error claro (y sin credenciales) si el recurso no existe.
pub fn cargar_recurso(bd: &rusqlite::Connection, comando: &Value) -> Result<ConexionBd, String> {
    use rusqlite::OptionalExtension;
    let recurso_id = texto(comando, "recurso_id");
    if !uuid_valido(&recurso_id) {
        return Err("recurso_id no es un UUID válido".into());
    }
    asegurar_tabla_recursos(bd)?;
    let fila = bd.query_row(
        "SELECT nombre, tipo, host, puerto, usuario, contrasena, base_datos, ruta
         FROM recursos_bd WHERE id=?1",
        rusqlite::params![recurso_id],
        |f| Ok((
            f.get::<_, String>(0)?, f.get::<_, String>(1)?,
            f.get::<_, String>(2)?, f.get::<_, Option<i64>>(3)?,
            f.get::<_, String>(4)?, f.get::<_, String>(5)?,
            f.get::<_, String>(6)?, f.get::<_, String>(7)?,
        )),
    ).optional().map_err(|e| format!("no se pudo leer el recurso: {e}"))?;
    let (nombre, tipo, host, puerto, usuario, contrasena, base_datos, ruta) =
        fila.ok_or_else(|| format!(
            "no existe ningún recurso de base de datos con id {recurso_id} en el agente"))?;
    let conexion = ConexionBd {
        tipo, nombre, host,
        puerto: puerto.and_then(|p| u16::try_from(p).ok()),
        usuario, contrasena, base_datos, ruta,
    };
    conexion.validar().map(|_| conexion)
}

pub fn respuesta_error_listar(error: String) -> Value {
    json!({ "ok": false, "tablas": [], "error": error })
}

pub fn respuesta_error_esquema(error: String) -> Value {
    json!({ "ok": false, "tablas": [], "relaciones": [], "error": error })
}

fn respuesta_error_consultar_pagina(pagina: u64, error: String) -> Value {
    json!({ "ok": false, "columnas": [], "filas": [], "total": 0,
            "pagina": pagina, "por_pagina": POR_PAGINA, "error": error })
}

pub fn respuesta_error_consultar(comando: &Value, error: String) -> Value {
    respuesta_error_consultar_pagina(pagina_desde_json(comando).unwrap_or(1), error)
}

/// Cita un identificador según el dialecto. Solo se llama con
/// nombres ya validados contra el catálogo, pero aun así se escapa
/// el carácter de cierre por si el nombre real lo contiene.
fn citar_identificador(tipo: &str, nombre: &str) -> String {
    match tipo {
        "mysql" => format!("`{}`", nombre.replace('`', "``")),
        "sqlserver" => format!("[{}]", nombre.replace(']', "]]")),
        _ => format!("\"{}\"", nombre.replace('"', "\"\"")),
    }
}

fn nombre_cualificado(tipo: &str, tabla: &TablaBd) -> String {
    if tabla.esquema.is_empty() {
        citar_identificador(tipo, &tabla.nombre)
    } else {
        format!("{}.{}", citar_identificador(tipo, &tabla.esquema),
                citar_identificador(tipo, &tabla.nombre))
    }
}

/// Resuelve la tabla pedida contra la lista real del catálogo.
/// Sin esquema se acepta si el nombre es único; con esquema debe
/// coincidir la pareja exacta. En SQLite el esquema es "" (se acepta
/// también "main", que es como se llama internamente).
fn resolver_tabla(tipo: &str, tablas: &[TablaBd], esquema: &str, tabla: &str)
    -> Result<TablaBd, String>
{
    let esquema = if tipo == "sqlite" && esquema == "main" { "" } else { esquema };
    let candidatas: Vec<&TablaBd> = tablas.iter()
        .filter(|t| t.nombre == tabla
            && (esquema.is_empty() || t.esquema == esquema))
        .collect();
    match candidatas.len() {
        1 => Ok(candidatas[0].clone()),
        0 => Err(if esquema.is_empty() {
            format!("la tabla «{tabla}» no existe en la base de datos del recurso")
        } else {
            format!("la tabla «{esquema}.{tabla}» no existe en la base de datos del recurso")
        }),
        _ => Err(format!(
            "hay varias tablas llamadas «{tabla}» en esquemas distintos; indica el esquema")),
    }
}

/// Valida la columna de orden contra las columnas reales.
fn validar_orden(columnas: &[ColumnaBd], consulta: &ConsultaTabla)
    -> Result<Option<String>, String>
{
    match &consulta.orden_columna {
        None => Ok(None),
        Some(nombre) if columnas.iter().any(|c| &c.nombre == nombre) => {
            Ok(Some(nombre.clone()))
        }
        Some(nombre) => Err(format!(
            "la columna de ordenación «{nombre}» no existe en la tabla")),
    }
}

/// Tipos por los que no se puede ordenar (o no tiene sentido) en
/// cada motor: se evitan como orden por defecto para que la
/// paginación no falle con tablas que empiezan por una de ellas.
fn columna_ordenable(tipo: &str, tipo_base: &str) -> bool {
    match tipo {
        "postgresql" => !matches!(tipo_base, "json" | "xml"),
        "mysql" => !matches!(tipo_base,
            "geometry" | "point" | "linestring" | "polygon" | "multipoint"
            | "multilinestring" | "multipolygon" | "geometrycollection"),
        "sqlserver" => !matches!(tipo_base,
            "xml" | "text" | "ntext" | "image" | "geography" | "geometry"
            | "hierarchyid" | "sql_variant" | "cursor" | "table"),
        _ => true,
    }
}

/// Cláusula ORDER BY: la columna pedida o, por defecto, la primera
/// ordenable (orden estable para paginar). Como desempate se añade
/// la primera columna ordenable si no es ya la principal.
fn clausula_orden(tipo: &str, columnas: &[ColumnaBd],
                  orden_explicito: &Option<String>, direccion: &str) -> String {
    let primera = columnas.iter()
        .find(|c| columna_ordenable(tipo, &c.tipo_base))
        .map(|c| c.nombre.clone());
    let principal = orden_explicito.clone().or_else(|| primera.clone());
    let Some(principal) = principal else { return String::new() };
    let direccion_sql = if direccion == "desc" { "DESC" } else { "ASC" };
    let mut clausula = format!(" ORDER BY {} {direccion_sql}",
                               citar_identificador(tipo, &principal));
    if let Some(primera) = primera {
        if primera != principal {
            clausula.push_str(&format!(", {} ASC",
                                       citar_identificador(tipo, &primera)));
        }
    }
    clausula
}

/// Expresión SELECT de una columna, normalizada para que el valor
/// llegue en un tipo conocido: enteros, reales y booleanos como
/// tales; decimales, fechas y demás como texto sin perder precisión;
/// blobs recortados a 65 bytes en el servidor (64 para mostrar y 1
/// para saber que hay más) donde el motor lo permite.
fn expresion_columna(tipo: &str, columna: &ColumnaBd) -> String {
    let q = citar_identificador(tipo, &columna.nombre);
    let base = columna.tipo_base.as_str();
    match tipo {
        "postgresql" => match base {
            "boolean" => format!("{q}::boolean"),
            "smallint" | "integer" | "bigint" => format!("{q}::bigint"),
            "real" | "double precision" => format!("{q}::double precision"),
            "bytea" => format!("substring({q} from 1 for 65)::bytea"),
            _ => format!("{q}::text"),
        },
        "mysql" => match base {
            "tinyblob" | "blob" | "mediumblob" | "longblob" | "binary"
            | "varbinary" | "geometry" | "point" | "linestring" | "polygon"
            | "multipoint" | "multilinestring" | "multipolygon"
            | "geometrycollection" => format!("SUBSTRING({q}, 1, 65)"),
            _ => q,
        },
        "sqlserver" => match base {
            "tinyint" | "smallint" | "int" | "bigint" => format!("CAST({q} AS BIGINT)"),
            "bit" => format!("CAST({q} AS BIT)"),
            "float" | "real" => format!("CAST({q} AS FLOAT)"),
            "decimal" | "numeric" | "money" | "smallmoney" =>
                format!("CAST({q} AS VARCHAR(50))"),
            "date" => format!("CONVERT(VARCHAR(10), {q}, 23)"),
            "time" => format!("CAST({q} AS VARCHAR(30))"),
            "datetime" | "smalldatetime" | "datetime2" =>
                format!("CONVERT(VARCHAR(30), {q}, 121)"),
            "datetimeoffset" => format!("CONVERT(VARCHAR(40), {q}, 121)"),
            "uniqueidentifier" => format!("CAST({q} AS VARCHAR(36))"),
            "binary" | "varbinary" | "image" =>
                format!("CAST(SUBSTRING({q}, 1, 65) AS VARBINARY(65))"),
            "timestamp" | "rowversion" => format!("CAST({q} AS VARBINARY(8))"),
            "char" | "nchar" => format!("RTRIM(CAST({q} AS NVARCHAR(MAX)))"),
            "varchar" | "nvarchar" | "text" | "ntext" | "xml" =>
                format!("CAST({q} AS NVARCHAR(MAX))"),
            _ => format!("TRY_CAST({q} AS NVARCHAR(MAX))"),
        },
        _ => q,
    }
}

fn sql_total(tipo: &str, tabla: &TablaBd) -> String {
    let conteo = if tipo == "sqlserver" { "COUNT_BIG(*)" } else { "COUNT(*)" };
    format!("SELECT {conteo} FROM {}", nombre_cualificado(tipo, tabla))
}

fn sql_consulta(tipo: &str, tabla: &TablaBd, columnas: &[ColumnaBd],
                orden_explicito: &Option<String>, consulta: &ConsultaTabla) -> String {
    let expresiones: Vec<String> = columnas.iter()
        .map(|c| expresion_columna(tipo, c)).collect();
    let orden = clausula_orden(tipo, columnas, orden_explicito,
                               &consulta.orden_direccion);
    // Enteros validados (página acotada en pagina_desde_json).
    let desplazamiento = (consulta.pagina - 1) * POR_PAGINA;
    if tipo == "sqlserver" {
        // OFFSET/FETCH exige ORDER BY aunque sea vacío.
        let orden = if orden.is_empty() {
            " ORDER BY (SELECT NULL)".to_string()
        } else { orden };
        format!("SELECT {} FROM {}{orden} OFFSET {desplazamiento} ROWS \
                 FETCH NEXT {POR_PAGINA} ROWS ONLY",
                expresiones.join(", "), nombre_cualificado(tipo, tabla))
    } else {
        format!("SELECT {} FROM {}{orden} LIMIT {POR_PAGINA} OFFSET {desplazamiento}",
                expresiones.join(", "), nombre_cualificado(tipo, tabla))
    }
}

/// Blob como cadena hexadecimal truncada: «0x…» con los primeros
/// 64 bytes y marcador si hay más (con el total si se conoce).
fn blob_a_string(bytes: &[u8], total: Option<usize>) -> Value {
    let mostrar = bytes.len().min(64);
    let hex: String = bytes[..mostrar].iter().map(|b| format!("{b:02x}")).collect();
    let hay_mas = total.map(|t| t > 64).unwrap_or(bytes.len() > 64);
    if hay_mas {
        match total {
            Some(t) => json!(format!("0x{hex}… ({t} bytes)")),
            None => json!(format!("0x{hex}… (truncado)")),
        }
    } else {
        json!(format!("0x{hex}"))
    }
}

/// Real como número JSON; NaN e infinitos no existen en JSON y van
/// como cadena.
fn real_a_json(valor: f64) -> Value {
    match serde_json::Number::from_f64(valor) {
        Some(n) => Value::Number(n),
        None if valor.is_nan() => json!("NaN"),
        None if valor > 0.0 => json!("Infinity"),
        None => json!("-Infinity"),
    }
}

/// Columnas JSON: el valor ya parseado si es JSON válido; si no, el
/// texto tal cual.
fn json_o_texto(texto: String) -> Value {
    serde_json::from_str(&texto).unwrap_or_else(|_| json!(texto))
}

// ---------- PostgreSQL ----------

/// Tablas y vistas del catálogo. `limite` (solo esquema_bd) acota
/// las filas leídas; es una constante interna, nunca texto del task.
fn catalogo_tablas_postgresql(cliente: &mut postgres::Client, limite: Option<usize>)
    -> Result<Vec<TablaBd>, String>
{
    let limite_sql = limite.map(|n| format!(" LIMIT {n}")).unwrap_or_default();
    let filas = cliente.query(
        &format!(
            "SELECT table_schema, table_name, table_type \
             FROM information_schema.tables \
             WHERE table_type IN ('BASE TABLE', 'VIEW') \
               AND table_schema NOT IN ('pg_catalog', 'information_schema') \
             ORDER BY table_schema, table_name{limite_sql}"),
        &[],
    ).map_err(|e| error_postgres(&e))?;
    Ok(filas.iter().map(|f| TablaBd {
        esquema: f.get(0), nombre: f.get(1),
        tipo: tipo_tabla(&f.get::<_, String>(2)),
    }).collect())
}

/// Tipo para mostrar a partir de information_schema.columns
/// (compartido por consultar_tabla_bd y esquema_bd).
fn formato_tipo_postgresql(
    data_type: &str, udt_name: &str,
    longitud: Option<i32>, precision: Option<i32>, escala: Option<i32>,
) -> String {
    match data_type {
        "ARRAY" => {
            // udt_name es el tipo del elemento con «_» delante y en
            // su nombre interno (int4, varchar…): se traduce al
            // nombre que se muestra en el resto de columnas.
            let elemento = match udt_name.trim_start_matches('_') {
                "int2" => "smallint",
                "int4" => "integer",
                "int8" => "bigint",
                "float4" => "real",
                "float8" => "double precision",
                "bool" => "boolean",
                "varchar" => "character varying",
                "bpchar" => "character",
                "timestamptz" => "timestamp with time zone",
                "timestamp" => "timestamp without time zone",
                "timetz" => "time with time zone",
                "time" => "time without time zone",
                otro => otro,
            };
            format!("{elemento}[]")
        }
        "USER-DEFINED" => udt_name.to_string(),
        "character varying" | "character" | "bit" | "bit varying" => {
            match longitud {
                Some(n) => format!("{data_type}({n})"),
                None => data_type.to_string(),
            }
        }
        "numeric" => match precision {
            Some(p) => format!("numeric({p},{})", escala.unwrap_or(0)),
            None => data_type.to_string(),
        },
        _ => data_type.to_string(),
    }
}

fn catalogo_columnas_postgresql(cliente: &mut postgres::Client, tabla: &TablaBd)
    -> Result<Vec<ColumnaBd>, String>
{
    let filas = cliente.query(
        "SELECT column_name, data_type, udt_name, character_maximum_length, \
                numeric_precision, numeric_scale \
         FROM information_schema.columns \
         WHERE table_schema = $1 AND table_name = $2 \
         ORDER BY ordinal_position",
        &[&tabla.esquema, &tabla.nombre],
    ).map_err(|e| error_postgres(&e))?;
    Ok(filas.iter().map(|f| {
        let nombre: String = f.get(0);
        let data_type: String = f.get(1);
        let udt_name: String = f.get(2);
        let longitud: Option<i32> = f.get(3);
        let precision: Option<i32> = f.get(4);
        let escala: Option<i32> = f.get(5);
        let tipo = formato_tipo_postgresql(
            &data_type, &udt_name, longitud, precision, escala);
        ColumnaBd { nombre, tipo, tipo_base: data_type.to_lowercase() }
    }).collect())
}

fn valor_postgresql(fila: &postgres::Row, indice: usize, columna: &ColumnaBd) -> Value {
    // La expresión SELECT ya normalizó el tipo (ver expresion_columna).
    match columna.tipo_base.as_str() {
        "boolean" => match fila.get::<_, Option<bool>>(indice) {
            Some(v) => json!(v), None => Value::Null,
        },
        "smallint" | "integer" | "bigint" => match fila.get::<_, Option<i64>>(indice) {
            Some(v) => json!(v), None => Value::Null,
        },
        "real" | "double precision" => match fila.get::<_, Option<f64>>(indice) {
            Some(v) => real_a_json(v), None => Value::Null,
        },
        "bytea" => match fila.get::<_, Option<Vec<u8>>>(indice) {
            Some(v) => blob_a_string(&v, None), None => Value::Null,
        },
        "json" | "jsonb" => match fila.get::<_, Option<String>>(indice) {
            Some(v) => json_o_texto(v), None => Value::Null,
        },
        // numeric/money/fechas/uuid/enums/arrays… llegan como texto
        // del propio PostgreSQL, sin perder precisión.
        _ => match fila.get::<_, Option<String>>(indice) {
            Some(v) => json!(v), None => Value::Null,
        },
    }
}

fn listar_tablas_postgresql(c: &ConexionBd) -> Result<Vec<TablaBd>, String> {
    let mut cliente = conectar_postgresql(c)?;
    catalogo_tablas_postgresql(&mut cliente, None)
}

fn consultar_postgresql(c: &ConexionBd, consulta: &ConsultaTabla)
    -> Result<ResultadoConsulta, String>
{
    let mut cliente = conectar_postgresql(c)?;
    let tablas = catalogo_tablas_postgresql(&mut cliente, None)?;
    let tabla = resolver_tabla("postgresql", &tablas, &consulta.esquema, &consulta.tabla)?;
    let columnas = catalogo_columnas_postgresql(&mut cliente, &tabla)?;
    if columnas.is_empty() {
        return Err(format!("la tabla «{}» no tiene columnas visibles", tabla.nombre));
    }
    let orden = validar_orden(&columnas, consulta)?;
    let total: i64 = cliente.query_one(&sql_total("postgresql", &tabla), &[])
        .map_err(|e| error_postgres(&e))?.get(0);
    let filas_sql = cliente.query(
        &sql_consulta("postgresql", &tabla, &columnas, &orden, consulta), &[],
    ).map_err(|e| error_postgres(&e))?;
    let filas = filas_sql.iter().map(|fila| {
        columnas.iter().enumerate()
            .map(|(i, col)| valor_postgresql(fila, i, col)).collect()
    }).collect();
    Ok(ResultadoConsulta { columnas, filas, total: total.max(0) as u64 })
}

fn esquema_postgresql(c: &ConexionBd) -> Result<EsquemaBd, String> {
    let mut cliente = conectar_postgresql(c)?;
    let tablas = catalogo_tablas_postgresql(
        &mut cliente, Some(MAX_TABLAS_ESQUEMA + 1))?;
    comprobar_limite(tablas.len(), MAX_TABLAS_ESQUEMA, "tablas/vistas")?;
    // Columnas de todas las tablas/vistas listadas, con nullable y
    // clave primaria del catálogo. Una fila más que el límite para
    // detectar el exceso sin truncar en silencio.
    let filas = cliente.query(
        &format!(
            "SELECT c.table_schema, c.table_name, c.column_name, c.data_type, \
                    c.udt_name, c.character_maximum_length, \
                    c.numeric_precision, c.numeric_scale, c.is_nullable, \
                    EXISTS (SELECT 1 \
                            FROM information_schema.table_constraints tc \
                            JOIN information_schema.key_column_usage kcu \
                              ON kcu.constraint_schema = tc.constraint_schema \
                             AND kcu.constraint_name = tc.constraint_name \
                             AND kcu.table_schema = tc.table_schema \
                             AND kcu.table_name = tc.table_name \
                            WHERE tc.constraint_type = 'PRIMARY KEY' \
                              AND tc.table_schema = c.table_schema \
                              AND tc.table_name = c.table_name \
                              AND kcu.column_name = c.column_name) \
             FROM information_schema.columns c \
             JOIN information_schema.tables t \
               ON t.table_schema = c.table_schema \
              AND t.table_name = c.table_name \
             WHERE t.table_type IN ('BASE TABLE', 'VIEW') \
               AND t.table_schema NOT IN ('pg_catalog', 'information_schema') \
             ORDER BY c.table_schema, c.table_name, c.ordinal_position \
             LIMIT {}", MAX_COLUMNAS_ESQUEMA + 1),
        &[],
    ).map_err(|e| error_postgres(&e))?;
    let columnas: Vec<(String, String, ColumnaEsquema)> = filas.iter().map(|f| {
        let data_type: String = f.get(3);
        let udt_name: String = f.get(4);
        (f.get(0), f.get(1), ColumnaEsquema {
            nombre: f.get(2),
            tipo: formato_tipo_postgresql(
                &data_type, &udt_name, f.get(5), f.get(6), f.get(7)),
            nullable: f.get::<_, String>(8) == "YES",
            clave_primaria: f.get(9),
        })
    }).collect();
    comprobar_limite(columnas.len(), MAX_COLUMNAS_ESQUEMA, "columnas")?;
    // Claves foráneas desde pg_catalog: conkey/confkey emparejan
    // cada columna de origen con la suya de destino también en las
    // compuestas (information_schema no da ese emparejamiento sin
    // rodeos). El origen se limita a las tablas listadas; el destino
    // puede estar en otro esquema.
    let filas = cliente.query(
        &format!(
            "SELECT con.conname, nso.nspname, ro.relname, ao.attname, \
                    nsd.nspname, rd.relname, ad.attname \
             FROM pg_constraint con \
             JOIN pg_class ro ON ro.oid = con.conrelid \
             JOIN pg_namespace nso ON nso.oid = ro.relnamespace \
             JOIN pg_class rd ON rd.oid = con.confrelid \
             JOIN pg_namespace nsd ON nsd.oid = rd.relnamespace \
             JOIN information_schema.tables t \
               ON t.table_schema = nso.nspname \
              AND t.table_name = ro.relname \
              AND t.table_type = 'BASE TABLE' \
             JOIN LATERAL unnest(con.conkey, con.confkey) \
                  WITH ORDINALITY AS k(num_o, num_d, ord) ON true \
             JOIN pg_attribute ao \
               ON ao.attrelid = ro.oid AND ao.attnum = k.num_o \
             JOIN pg_attribute ad \
               ON ad.attrelid = rd.oid AND ad.attnum = k.num_d \
             WHERE con.contype = 'f' \
               AND nso.nspname NOT IN ('pg_catalog', 'information_schema') \
             ORDER BY nso.nspname, ro.relname, con.conname, k.ord \
             LIMIT {}", MAX_RELACIONES_ESQUEMA + 1),
        &[],
    ).map_err(|e| error_postgres(&e))?;
    let relaciones: Vec<RelacionBd> = filas.iter().map(|f| RelacionBd {
        nombre: Some(f.get(0)),
        esquema_origen: esquema_opcional(&f.get::<_, String>(1)),
        tabla_origen: f.get(2),
        columna_origen: f.get(3),
        esquema_destino: esquema_opcional(&f.get::<_, String>(4)),
        tabla_destino: f.get(5),
        columna_destino: f.get(6),
    }).collect();
    comprobar_limite(relaciones.len(), MAX_RELACIONES_ESQUEMA, "relaciones")?;
    montar_esquema(tablas, columnas, relaciones)
}

// ---------- MySQL / MariaDB ----------

fn exigir_base_datos_mysql(c: &ConexionBd) -> Result<(), String> {
    if c.base_datos.is_empty() {
        return Err("el recurso no tiene una base de datos seleccionada; \
                    vuelve a guardarlo eligiendo una".into());
    }
    Ok(())
}

fn catalogo_tablas_mysql(conn: &mut mysql::Conn, limite: Option<usize>)
    -> Result<Vec<TablaBd>, String>
{
    use mysql::prelude::Queryable;
    let limite_sql = limite.map(|n| format!(" LIMIT {n}")).unwrap_or_default();
    let filas: Vec<(String, String, String)> = conn.query(format!(
        "SELECT table_schema, table_name, table_type \
         FROM information_schema.tables \
         WHERE table_schema = DATABASE() \
           AND table_type IN ('BASE TABLE', 'VIEW') \
         ORDER BY table_name{limite_sql}"),
    ).map_err(|e| format!("MySQL: {e}"))?;
    Ok(filas.into_iter().map(|(esquema, nombre, tipo)| TablaBd {
        nombre, esquema, tipo: tipo_tabla(&tipo),
    }).collect())
}

fn catalogo_columnas_mysql(conn: &mut mysql::Conn, tabla: &TablaBd)
    -> Result<Vec<ColumnaBd>, String>
{
    use mysql::prelude::Queryable;
    let filas: Vec<(String, String, String)> = conn.exec(
        "SELECT column_name, column_type, data_type \
         FROM information_schema.columns \
         WHERE table_schema = DATABASE() AND table_name = ? \
         ORDER BY ordinal_position",
        (tabla.nombre.clone(),),
    ).map_err(|e| format!("MySQL: {e}"))?;
    Ok(filas.into_iter().map(|(nombre, tipo, data_type)| ColumnaBd {
        nombre, tipo, tipo_base: data_type.to_lowercase(),
    }).collect())
}

fn fraccion_micros(micros: u32) -> String {
    if micros == 0 { return String::new(); }
    let texto = format!(".{micros:06}");
    texto.trim_end_matches('0').to_string()
}

fn valor_mysql(valor: mysql::Value, columna: &ColumnaBd) -> Value {
    use mysql::Value as V;
    match valor {
        V::NULL => Value::Null,
        // MySQL no tiene booleanos: BOOLEAN es tinyint(1). Una
        // columna así con 0/1 se devuelve como booleano.
        V::Int(v) if columna.tipo.starts_with("tinyint(1)") && (v == 0 || v == 1) => {
            json!(v == 1)
        }
        V::Int(v) => json!(v),
        V::UInt(v) => json!(v),
        V::Float(v) => real_a_json(v as f64),
        V::Double(v) => real_a_json(v),
        V::Date(anio, mes, dia, hora, minuto, segundo, micros) => {
            if columna.tipo_base == "date" {
                json!(format!("{anio:04}-{mes:02}-{dia:02}"))
            } else {
                json!(format!("{anio:04}-{mes:02}-{dia:02} \
                               {hora:02}:{minuto:02}:{segundo:02}{}",
                              fraccion_micros(micros)))
            }
        }
        V::Time(negativo, dias, hora, minuto, segundo, micros) => {
            let horas = dias * 24 + hora as u32;
            json!(format!("{}{horas:02}:{minuto:02}:{segundo:02}{}",
                          if negativo { "-" } else { "" },
                          fraccion_micros(micros)))
        }
        V::Bytes(bytes) => match columna.tipo_base.as_str() {
            // bit(1) también se usa como booleano en MySQL.
            "bit" if columna.tipo == "bit(1)" && bytes.len() == 1
                && bytes[0] <= 1 => json!(bytes[0] == 1),
            // Decimal llega como texto: se devuelve tal cual, sin
            // pasar por un float que perdería precisión.
            "json" => json_o_texto(String::from_utf8_lossy(&bytes).into_owned()),
            "tinyblob" | "blob" | "mediumblob" | "longblob" | "binary"
            | "varbinary" | "bit" | "geometry" | "point" | "linestring"
            | "polygon" | "multipoint" | "multilinestring" | "multipolygon"
            | "geometrycollection" => blob_a_string(&bytes, None),
            // Defensa: si algún valor numérico llegara como texto
            // (protocolo texto), se parsea según el tipo declarado.
            "tinyint" | "smallint" | "mediumint" | "int" | "bigint" | "year" => {
                let texto = String::from_utf8_lossy(&bytes);
                if columna.tipo.starts_with("tinyint(1)")
                    && (texto == "0" || texto == "1") {
                    json!(texto == "1")
                } else if columna.tipo.contains("unsigned") {
                    texto.parse::<u64>().map(|v| json!(v))
                        .unwrap_or_else(|_| json!(texto.into_owned()))
                } else {
                    texto.parse::<i64>().map(|v| json!(v))
                        .unwrap_or_else(|_| json!(texto.into_owned()))
                }
            }
            "float" | "double" | "real" => {
                let texto = String::from_utf8_lossy(&bytes);
                texto.parse::<f64>().map(real_a_json)
                    .unwrap_or_else(|_| json!(texto.into_owned()))
            }
            _ => json!(String::from_utf8_lossy(&bytes).into_owned()),
        },
    }
}

fn listar_tablas_mysql(c: &ConexionBd) -> Result<Vec<TablaBd>, String> {
    exigir_base_datos_mysql(c)?;
    let mut conn = conectar_mysql(c)?;
    catalogo_tablas_mysql(&mut conn, None)
}

fn consultar_mysql(c: &ConexionBd, consulta: &ConsultaTabla)
    -> Result<ResultadoConsulta, String>
{
    use mysql::prelude::Queryable;
    exigir_base_datos_mysql(c)?;
    let mut conn = conectar_mysql(c)?;
    let tablas = catalogo_tablas_mysql(&mut conn, None)?;
    let tabla = resolver_tabla("mysql", &tablas, &consulta.esquema, &consulta.tabla)?;
    let columnas = catalogo_columnas_mysql(&mut conn, &tabla)?;
    if columnas.is_empty() {
        return Err(format!("la tabla «{}» no tiene columnas visibles", tabla.nombre));
    }
    let orden = validar_orden(&columnas, consulta)?;
    let total: Option<u64> = conn.query_first(sql_total("mysql", &tabla))
        .map_err(|e| format!("MySQL: {e}"))?;
    // exec (protocolo binario) y no query (protocolo texto): así los
    // enteros, reales y fechas llegan ya tipados y no como texto.
    let filas_sql: Vec<mysql::Row> = conn.exec(
        sql_consulta("mysql", &tabla, &columnas, &orden, consulta), (),
    ).map_err(|e| format!("MySQL: {e}"))?;
    let filas = filas_sql.into_iter().map(|fila| {
        fila.unwrap().into_iter().zip(columnas.iter())
            .map(|(valor, col)| valor_mysql(valor, col)).collect()
    }).collect();
    Ok(ResultadoConsulta { columnas, filas, total: total.unwrap_or(0) })
}

fn esquema_mysql(c: &ConexionBd) -> Result<EsquemaBd, String> {
    use mysql::prelude::Queryable;
    exigir_base_datos_mysql(c)?;
    let mut conn = conectar_mysql(c)?;
    let tablas = catalogo_tablas_mysql(&mut conn, Some(MAX_TABLAS_ESQUEMA + 1))?;
    comprobar_limite(tablas.len(), MAX_TABLAS_ESQUEMA, "tablas/vistas")?;
    // Columnas de todas las tablas/vistas de la base de datos:
    // column_type es el tipo completo (varchar(50), decimal(10,2)…),
    // is_nullable el nulo y column_key = 'PRI' la clave primaria.
    let filas: Vec<(String, String, String, String, String, String)> = conn.query(
        format!(
            "SELECT c.table_schema, c.table_name, c.column_name, \
                    c.column_type, c.is_nullable, c.column_key \
             FROM information_schema.columns c \
             JOIN information_schema.tables t \
               ON t.table_schema = c.table_schema \
              AND t.table_name = c.table_name \
             WHERE c.table_schema = DATABASE() \
               AND t.table_type IN ('BASE TABLE', 'VIEW') \
             ORDER BY c.table_name, c.ordinal_position \
             LIMIT {}", MAX_COLUMNAS_ESQUEMA + 1),
    ).map_err(|e| format!("MySQL: {e}"))?;
    let columnas: Vec<(String, String, ColumnaEsquema)> = filas.into_iter()
        .map(|(esquema, tabla, nombre, tipo, is_nullable, column_key)| {
            (esquema, tabla, ColumnaEsquema {
                nombre, tipo,
                nullable: is_nullable == "YES",
                clave_primaria: column_key == "PRI",
            })
        }).collect();
    comprobar_limite(columnas.len(), MAX_COLUMNAS_ESQUEMA, "columnas")?;
    // Claves foráneas: key_column_usage da una fila por par de
    // columnas (también en las compuestas, ordenadas por
    // ordinal_position) y el destino puede estar en otra base de
    // datos (referenced_table_schema).
    let filas: Vec<(String, String, String, String, String, String, String)> =
        conn.query(format!(
            "SELECT constraint_name, table_schema, table_name, column_name, \
                    referenced_table_schema, referenced_table_name, \
                    referenced_column_name \
             FROM information_schema.key_column_usage \
             WHERE table_schema = DATABASE() \
               AND referenced_table_name IS NOT NULL \
               AND referenced_column_name IS NOT NULL \
             ORDER BY table_name, constraint_name, ordinal_position \
             LIMIT {}", MAX_RELACIONES_ESQUEMA + 1),
        ).map_err(|e| format!("MySQL: {e}"))?;
    let relaciones: Vec<RelacionBd> = filas.into_iter().map(
        |(nombre, esquema_o, tabla_o, columna_o, esquema_d, tabla_d, columna_d)| {
            RelacionBd {
                nombre: Some(nombre),
                esquema_origen: esquema_opcional(&esquema_o),
                tabla_origen: tabla_o,
                columna_origen: columna_o,
                esquema_destino: esquema_opcional(&esquema_d),
                tabla_destino: tabla_d,
                columna_destino: columna_d,
            }
        }).collect();
    comprobar_limite(relaciones.len(), MAX_RELACIONES_ESQUEMA, "relaciones")?;
    montar_esquema(tablas, columnas, relaciones)
}

// ---------- SQL Server ----------

async fn catalogo_tablas_sqlserver(
    cliente: &mut ClienteSqlServer, limite: Option<usize>,
) -> Result<Vec<TablaBd>, String>
{
    let limite_sql = limite.map(|n| format!("TOP ({n}) ")).unwrap_or_default();
    let filas = consultar_sqlserver(cliente,
        &format!(
            "SELECT {limite_sql}s.name, o.name, o.type FROM sys.objects o \
             JOIN sys.schemas s ON s.schema_id = o.schema_id \
             WHERE o.type IN ('U', 'V') AND o.is_ms_shipped = 0 \
             ORDER BY s.name, o.name"),
        &[],
    ).await?;
    Ok(filas.iter().filter_map(|f| {
        Some(TablaBd {
            esquema: f.get::<&str, _>(0)?.to_string(),
            nombre: f.get::<&str, _>(1)?.to_string(),
            tipo: tipo_tabla(f.get::<&str, _>(2)?),
        })
    }).collect())
}

/// Tipo para mostrar en SQL Server (compartido por
/// consultar_tabla_bd y esquema_bd): el alias declarado si lo hay;
/// si no, el tipo del sistema con su longitud/precisión.
fn formato_tipo_sqlserver(
    tipo_declarado: &str, tipo_sistema: &str,
    max_length: i16, precision: u8, escala: u8,
) -> String {
    if tipo_declarado != tipo_sistema {
        return tipo_declarado.to_string();
    }
    match tipo_sistema {
        "varchar" | "char" | "varbinary" | "binary" => {
            if max_length < 0 { format!("{tipo_sistema}(max)") }
            else { format!("{tipo_sistema}({max_length})") }
        }
        "nvarchar" | "nchar" => {
            if max_length < 0 { format!("{tipo_sistema}(max)") }
            else { format!("{tipo_sistema}({})", max_length / 2) }
        }
        "decimal" | "numeric" => format!("{tipo_sistema}({precision},{escala})"),
        "datetime2" | "time" | "datetimeoffset" =>
            format!("{tipo_sistema}({escala})"),
        _ => tipo_sistema.to_string(),
    }
}

async fn catalogo_columnas_sqlserver(cliente: &mut ClienteSqlServer, tabla: &TablaBd)
    -> Result<Vec<ColumnaBd>, String>
{
    // t es el tipo declarado (puede ser un alias definido por el
    // usuario) y st el tipo del sistema que hay debajo, que es el
    // que decide la conversión.
    let filas = consultar_sqlserver(cliente,
        "SELECT c.name, t.name, st.name, c.max_length, c.precision, c.scale \
         FROM sys.columns c \
         JOIN sys.objects o ON o.object_id = c.object_id \
         JOIN sys.schemas s ON s.schema_id = o.schema_id \
         JOIN sys.types t ON t.user_type_id = c.user_type_id \
         JOIN sys.types st ON st.user_type_id = c.system_type_id \
         WHERE s.name = @P1 AND o.name = @P2 \
         ORDER BY c.column_id",
        &[&tabla.esquema.as_str(), &tabla.nombre.as_str()],
    ).await?;
    Ok(filas.iter().filter_map(|f| {
        let nombre = f.get::<&str, _>(0)?.to_string();
        let tipo_declarado = f.get::<&str, _>(1)?.to_string();
        let tipo_sistema = f.get::<&str, _>(2)?.to_string();
        let max_length: i16 = f.get(3).unwrap_or(0);
        let precision: u8 = f.get(4).unwrap_or(0);
        let escala: u8 = f.get(5).unwrap_or(0);
        let tipo = formato_tipo_sqlserver(
            &tipo_declarado, &tipo_sistema, max_length, precision, escala);
        Some(ColumnaBd { nombre, tipo, tipo_base: tipo_sistema.to_lowercase() })
    }).collect())
}

fn formatear_fecha_hora(fecha: chrono::NaiveDateTime) -> String {
    use chrono::Timelike;
    let base = fecha.format("%Y-%m-%d %H:%M:%S").to_string();
    let nanos = fecha.time().nanosecond();
    if nanos == 0 {
        base
    } else {
        let fraccion = format!(".{nanos:09}");
        format!("{base}{}", fraccion.trim_end_matches('0'))
    }
}

fn fecha_sqlserver(dias: i64, anio_base: i32) -> chrono::NaiveDate {
    chrono::NaiveDate::from_ymd_opt(anio_base, 1, 1).unwrap()
        + chrono::Duration::days(dias)
}

fn hora_sqlserver(incrementos: u64, escala: u8) -> chrono::NaiveTime {
    // Incrementos de 10^-escala segundos (escala máxima 7).
    let nanos = incrementos as i64 * 10i64.pow(9u32.saturating_sub(escala as u32));
    chrono::NaiveTime::from_hms_opt(0, 0, 0).unwrap()
        + chrono::Duration::nanoseconds(nanos)
}

/// Conversión genérica por variante: la expresión SELECT ya
/// normalizó casi todo (decimales y fechas llegan como texto), pero
/// así cualquier tipo inesperado también sale con un valor válido.
fn valor_sqlserver(dato: &tiberius::ColumnData<'static>) -> Value {
    use tiberius::ColumnData as D;
    match dato {
        D::U8(Some(v)) => json!(v),
        D::I16(Some(v)) => json!(v),
        D::I32(Some(v)) => json!(v),
        D::I64(Some(v)) => json!(v),
        D::F32(Some(v)) => real_a_json(*v as f64),
        D::F64(Some(v)) => real_a_json(*v),
        D::Bit(Some(v)) => json!(v),
        D::String(Some(v)) => json!(v.as_ref()),
        D::Guid(Some(v)) => json!(v.to_string()),
        D::Binary(Some(v)) => blob_a_string(v, None),
        D::Numeric(Some(n)) => {
            // A mano: el Display de tiberius formatea mal los
            // negativos con parte decimal (p. ej. -1.-25).
            let escala = n.scale() as usize;
            let valor = n.value();
            if escala == 0 {
                json!(valor.to_string())
            } else {
                let digitos = format!("{:0>ancho$}", valor.abs(), ancho = escala + 1);
                let (entero, decimal) = digitos.split_at(digitos.len() - escala);
                json!(format!("{}{entero}.{decimal}",
                              if valor < 0 { "-" } else { "" }))
            }
        }
        D::Xml(Some(v)) => json!(v.to_string()),
        D::DateTime(Some(v)) => {
            // Días desde 1900-01-01 y fragmentos de 1/300 s.
            let fecha = fecha_sqlserver(v.days() as i64, 1900);
            let nanos = v.seconds_fragments() as i64 * 1_000_000_000 / 300;
            let hora = chrono::NaiveTime::from_hms_opt(0, 0, 0).unwrap()
                + chrono::Duration::nanoseconds(nanos);
            json!(formatear_fecha_hora(chrono::NaiveDateTime::new(fecha, hora)))
        }
        D::SmallDateTime(Some(v)) => {
            let fecha = fecha_sqlserver(v.days() as i64, 1900);
            let hora = chrono::NaiveTime::from_hms_opt(0, 0, 0).unwrap()
                + chrono::Duration::minutes(v.seconds_fragments() as i64);
            json!(formatear_fecha_hora(chrono::NaiveDateTime::new(fecha, hora)))
        }
        D::Time(Some(v)) => {
            use chrono::Timelike;
            let hora = hora_sqlserver(v.increments(), v.scale());
            let base = hora.format("%H:%M:%S").to_string();
            let nanos = hora.nanosecond();
            if nanos == 0 {
                json!(base)
            } else {
                let fraccion = format!(".{nanos:09}");
                json!(format!("{base}{}", fraccion.trim_end_matches('0')))
            }
        }
        D::Date(Some(v)) => {
            json!(fecha_sqlserver(v.days() as i64, 1).format("%Y-%m-%d").to_string())
        }
        D::DateTime2(Some(v)) => {
            let fecha = fecha_sqlserver(v.date().days() as i64, 1);
            let hora = hora_sqlserver(v.time().increments(), v.time().scale());
            json!(formatear_fecha_hora(chrono::NaiveDateTime::new(fecha, hora)))
        }
        D::DateTimeOffset(Some(v)) => {
            let dt = v.datetime2();
            let fecha = fecha_sqlserver(dt.date().days() as i64, 1);
            let hora = hora_sqlserver(dt.time().increments(), dt.time().scale());
            let desplazamiento = v.offset() as i32;
            let signo = if desplazamiento < 0 { "-" } else { "+" };
            let absoluto = desplazamiento.abs();
            json!(format!("{} {signo}{:02}:{:02}",
                formatear_fecha_hora(chrono::NaiveDateTime::new(fecha, hora)),
                absoluto / 60, absoluto % 60))
        }
        _ => Value::Null,
    }
}

async fn listar_tablas_sqlserver(c: &ConexionBd) -> Result<Vec<TablaBd>, String> {
    let mut cliente = conectar_sqlserver(c).await?;
    catalogo_tablas_sqlserver(&mut cliente, None).await
}

async fn consultar_sqlserver_tabla(c: &ConexionBd, consulta: &ConsultaTabla)
    -> Result<ResultadoConsulta, String>
{
    let mut cliente = conectar_sqlserver(c).await?;
    let tablas = catalogo_tablas_sqlserver(&mut cliente, None).await?;
    let tabla = resolver_tabla("sqlserver", &tablas, &consulta.esquema, &consulta.tabla)?;
    let columnas = catalogo_columnas_sqlserver(&mut cliente, &tabla).await?;
    if columnas.is_empty() {
        return Err(format!("la tabla «{}» no tiene columnas visibles", tabla.nombre));
    }
    let orden = validar_orden(&columnas, consulta)?;
    let filas_total = consultar_sqlserver(
        &mut cliente, &sql_total("sqlserver", &tabla), &[]).await?;
    let total = filas_total.first()
        .and_then(|f| f.cells().next())
        .map(|(_, dato)| match valor_sqlserver(dato) {
            Value::Number(n) => n.as_u64().unwrap_or(0),
            _ => 0,
        }).unwrap_or(0);
    let filas_sql = consultar_sqlserver(&mut cliente,
        &sql_consulta("sqlserver", &tabla, &columnas, &orden, consulta), &[]).await?;
    let filas = filas_sql.iter().map(|fila| {
        fila.cells().map(|(_, dato)| valor_sqlserver(dato)).collect()
    }).collect();
    Ok(ResultadoConsulta { columnas, filas, total })
}

/// Texto obligatorio de una fila de catálogo de SQL Server: si
/// viniera nulo es un error explícito, no una fila descartada en
/// silencio.
fn texto_catalogo_sqlserver(fila: &tiberius::Row, indice: usize)
    -> Result<String, String>
{
    fila.get::<&str, _>(indice).map(|s| s.to_string())
        .ok_or_else(|| "SQL Server: el catálogo devolvió un nombre nulo".to_string())
}

async fn esquema_sqlserver(c: &ConexionBd) -> Result<EsquemaBd, String> {
    let mut cliente = conectar_sqlserver(c).await?;
    let tablas = catalogo_tablas_sqlserver(
        &mut cliente, Some(MAX_TABLAS_ESQUEMA + 1)).await?;
    comprobar_limite(tablas.len(), MAX_TABLAS_ESQUEMA, "tablas/vistas")?;
    // Columnas de todas las tablas/vistas listadas: is_nullable de
    // sys.columns y clave primaria del índice is_primary_key (sin
    // las columnas incluidas de un índice no agrupado, que no
    // forman parte de la clave).
    let filas = consultar_sqlserver(&mut cliente,
        &format!(
            "SELECT TOP ({}) s.name, o.name, c.name, t.name, st.name, \
                    c.max_length, c.precision, c.scale, c.is_nullable, \
                    CAST(CASE WHEN pk.column_id IS NULL THEN 0 ELSE 1 END AS BIT) \
             FROM sys.columns c \
             JOIN sys.objects o ON o.object_id = c.object_id \
             JOIN sys.schemas s ON s.schema_id = o.schema_id \
             JOIN sys.types t ON t.user_type_id = c.user_type_id \
             JOIN sys.types st ON st.user_type_id = c.system_type_id \
             LEFT JOIN (SELECT ic.object_id, ic.column_id \
                        FROM sys.indexes i \
                        JOIN sys.index_columns ic \
                          ON ic.object_id = i.object_id \
                         AND ic.index_id = i.index_id \
                        WHERE i.is_primary_key = 1 \
                          AND ic.is_included_column = 0) pk \
               ON pk.object_id = c.object_id AND pk.column_id = c.column_id \
             WHERE o.type IN ('U', 'V') AND o.is_ms_shipped = 0 \
             ORDER BY s.name, o.name, c.column_id",
            MAX_COLUMNAS_ESQUEMA + 1),
        &[],
    ).await?;
    let mut columnas: Vec<(String, String, ColumnaEsquema)> =
        Vec::with_capacity(filas.len());
    for f in &filas {
        columnas.push((
            texto_catalogo_sqlserver(f, 0)?,
            texto_catalogo_sqlserver(f, 1)?,
            ColumnaEsquema {
                nombre: texto_catalogo_sqlserver(f, 2)?,
                tipo: formato_tipo_sqlserver(
                    &texto_catalogo_sqlserver(f, 3)?,
                    &texto_catalogo_sqlserver(f, 4)?,
                    f.get(5).unwrap_or(0),
                    f.get(6).unwrap_or(0),
                    f.get(7).unwrap_or(0)),
                nullable: f.get::<bool, _>(8).unwrap_or(true),
                clave_primaria: f.get::<bool, _>(9).unwrap_or(false),
            },
        ));
    }
    comprobar_limite(columnas.len(), MAX_COLUMNAS_ESQUEMA, "columnas")?;
    // Claves foráneas: sys.foreign_key_columns da una fila por par
    // de columnas, en orden de la restricción (constraint_column_id).
    let filas = consultar_sqlserver(&mut cliente,
        &format!(
            "SELECT TOP ({}) fk.name, so.name, po.name, pc.name, \
                    sd.name, rd.name, rc.name \
             FROM sys.foreign_keys fk \
             JOIN sys.foreign_key_columns fkc \
               ON fkc.constraint_object_id = fk.object_id \
             JOIN sys.objects po ON po.object_id = fk.parent_object_id \
             JOIN sys.schemas so ON so.schema_id = po.schema_id \
             JOIN sys.columns pc \
               ON pc.object_id = po.object_id \
              AND pc.column_id = fkc.parent_column_id \
             JOIN sys.objects rd ON rd.object_id = fk.referenced_object_id \
             JOIN sys.schemas sd ON sd.schema_id = rd.schema_id \
             JOIN sys.columns rc \
               ON rc.object_id = rd.object_id \
              AND rc.column_id = fkc.referenced_column_id \
             WHERE po.type = 'U' AND po.is_ms_shipped = 0 \
             ORDER BY so.name, po.name, fk.name, fkc.constraint_column_id",
            MAX_RELACIONES_ESQUEMA + 1),
        &[],
    ).await?;
    let mut relaciones: Vec<RelacionBd> = Vec::with_capacity(filas.len());
    for f in &filas {
        relaciones.push(RelacionBd {
            nombre: Some(texto_catalogo_sqlserver(f, 0)?),
            esquema_origen: esquema_opcional(&texto_catalogo_sqlserver(f, 1)?),
            tabla_origen: texto_catalogo_sqlserver(f, 2)?,
            columna_origen: texto_catalogo_sqlserver(f, 3)?,
            esquema_destino: esquema_opcional(&texto_catalogo_sqlserver(f, 4)?),
            tabla_destino: texto_catalogo_sqlserver(f, 5)?,
            columna_destino: texto_catalogo_sqlserver(f, 6)?,
        });
    }
    comprobar_limite(relaciones.len(), MAX_RELACIONES_ESQUEMA, "relaciones")?;
    montar_esquema(tablas, columnas, relaciones)
}

// ---------- SQLite ----------

fn catalogo_tablas_sqlite(bd: &rusqlite::Connection, limite: Option<usize>)
    -> Result<Vec<TablaBd>, String>
{
    let limite_sql = limite.map(|n| format!(" LIMIT {n}")).unwrap_or_default();
    let mut stmt = bd.prepare(&format!(
        "SELECT type, name FROM sqlite_master \
         WHERE type IN ('table', 'view') AND name NOT LIKE 'sqlite\\_%' ESCAPE '\\' \
         ORDER BY name{limite_sql}"),
    ).map_err(|e| format!("SQLite: {e}"))?;
    let filas = stmt.query_map([], |f| {
        Ok((f.get::<_, String>(0)?, f.get::<_, String>(1)?))
    }).map_err(|e| format!("SQLite: {e}"))?;
    let mut tablas = Vec::new();
    for fila in filas {
        let (tipo, nombre) = fila.map_err(|e| format!("SQLite: {e}"))?;
        tablas.push(TablaBd {
            nombre,
            esquema: String::new(),
            tipo: tipo_tabla(&tipo),
        });
    }
    Ok(tablas)
}

fn catalogo_columnas_sqlite(bd: &rusqlite::Connection, tabla: &TablaBd)
    -> Result<Vec<ColumnaBd>, String>
{
    // table_xinfo incluye columnas generadas; hidden=1 son columnas
    // ocultas de tablas virtuales, que no se pueden consultar así.
    // El nombre ya viene validado del catálogo y va citado.
    let sql = format!("PRAGMA table_xinfo({})",
                      citar_identificador("sqlite", &tabla.nombre));
    let mut stmt = bd.prepare(&sql).map_err(|e| format!("SQLite: {e}"))?;
    let mut filas = stmt.query([]).map_err(|e| format!("SQLite: {e}"))?;
    let mut columnas = Vec::new();
    while let Some(fila) = filas.next().map_err(|e| format!("SQLite: {e}"))? {
        let nombre: String = fila.get(1).map_err(|e| format!("SQLite: {e}"))?;
        let tipo: String = fila.get(2).map_err(|e| format!("SQLite: {e}"))?;
        let oculto: i64 = fila.get(6).map_err(|e| format!("SQLite: {e}"))?;
        if oculto == 1 { continue; }
        columnas.push(ColumnaBd {
            nombre, tipo_base: tipo.to_lowercase(), tipo,
        });
    }
    Ok(columnas)
}

fn valor_sqlite(valor: rusqlite::types::ValueRef<'_>, columna: &ColumnaBd) -> Value {
    use rusqlite::types::ValueRef as V;
    match valor {
        V::Null => Value::Null,
        V::Integer(v) => {
            // SQLite no tiene booleanos: una columna declarada
            // BOOLEAN guarda 0/1 y se devuelve como booleano.
            if columna.tipo_base.contains("bool") && (v == 0 || v == 1) {
                json!(v == 1)
            } else {
                json!(v)
            }
        }
        V::Real(v) => real_a_json(v),
        V::Text(bytes) => json!(String::from_utf8_lossy(bytes).into_owned()),
        V::Blob(bytes) => blob_a_string(bytes, Some(bytes.len())),
    }
}

fn listar_tablas_sqlite(c: &ConexionBd) -> Result<Vec<TablaBd>, String> {
    let bd = abrir_sqlite(c)?;
    catalogo_tablas_sqlite(&bd, None)
}

fn consultar_sqlite(c: &ConexionBd, consulta: &ConsultaTabla)
    -> Result<ResultadoConsulta, String>
{
    let bd = abrir_sqlite(c)?;
    let tablas = catalogo_tablas_sqlite(&bd, None)?;
    let tabla = resolver_tabla("sqlite", &tablas, &consulta.esquema, &consulta.tabla)?;
    let columnas = catalogo_columnas_sqlite(&bd, &tabla)?;
    if columnas.is_empty() {
        return Err(format!("la tabla «{}» no tiene columnas visibles", tabla.nombre));
    }
    let orden = validar_orden(&columnas, consulta)?;
    let total: i64 = bd.query_row(&sql_total("sqlite", &tabla), [],
        |f| f.get(0)).map_err(|e| format!("SQLite: {e}"))?;
    let mut stmt = bd.prepare(
        &sql_consulta("sqlite", &tabla, &columnas, &orden, consulta),
    ).map_err(|e| format!("SQLite: {e}"))?;
    let mut filas_sql = stmt.query([]).map_err(|e| format!("SQLite: {e}"))?;
    let mut filas = Vec::new();
    while let Some(fila) = filas_sql.next().map_err(|e| format!("SQLite: {e}"))? {
        let mut valores = Vec::with_capacity(columnas.len());
        for (i, columna) in columnas.iter().enumerate() {
            let valor = fila.get_ref(i).map_err(|e| format!("SQLite: {e}"))?;
            valores.push(valor_sqlite(valor, columna));
        }
        filas.push(valores);
    }
    Ok(ResultadoConsulta { columnas, filas, total: total.max(0) as u64 })
}

fn esquema_sqlite(c: &ConexionBd) -> Result<EsquemaBd, String> {
    let bd = abrir_sqlite(c)?;
    let tablas = catalogo_tablas_sqlite(&bd, Some(MAX_TABLAS_ESQUEMA + 1))?;
    comprobar_limite(tablas.len(), MAX_TABLAS_ESQUEMA, "tablas/vistas")?;
    // Columnas de todas las tablas/vistas con las funciones pragma
    // del catálogo. hidden = 1 son las columnas ocultas de tablas
    // virtuales, que tampoco se consultan en consultar_tabla_bd;
    // las generadas (2/3) sí van.
    struct FilaColumna {
        tabla: String,
        nombre: String,
        tipo: String,
        notnull: bool,
        /// Posición en la clave primaria (1..n), 0 si no forma parte.
        pk: i64,
    }
    let mut stmt = bd.prepare(&format!(
        "SELECT m.name, p.name, p.type, p.\"notnull\", p.pk \
         FROM sqlite_master m \
         JOIN pragma_table_xinfo(m.name) p \
         WHERE m.type IN ('table', 'view') \
           AND m.name NOT LIKE 'sqlite\\_%' ESCAPE '\\' \
           AND p.hidden <> 1 \
         ORDER BY m.name, p.cid \
         LIMIT {}", MAX_COLUMNAS_ESQUEMA + 1),
    ).map_err(|e| format!("SQLite: {e}"))?;
    let filas = stmt.query_map([], |f| {
        Ok(FilaColumna {
            tabla: f.get(0)?,
            nombre: f.get(1)?,
            tipo: f.get::<_, Option<String>>(2)?.unwrap_or_default(),
            notnull: f.get::<_, i64>(3)? != 0,
            pk: f.get(4)?,
        })
    }).map_err(|e| format!("SQLite: {e}"))?;
    let mut filas_columna: Vec<FilaColumna> = Vec::new();
    for fila in filas {
        filas_columna.push(fila.map_err(|e| format!("SQLite: {e}"))?);
    }
    comprobar_limite(filas_columna.len(), MAX_COLUMNAS_ESQUEMA, "columnas")?;
    // Clave primaria de cada tabla en orden, para resolver las
    // claves foráneas que no nombran la columna destino, y tablas
    // cuya única columna de clave es INTEGER (alias del rowid: no
    // puede ser nula aunque pragma diga notnull = 0; en el resto de
    // claves de tablas rowid SQLite sí admite nulos y se respeta lo
    // que dice el catálogo).
    let mut pk_por_tabla: std::collections::HashMap<String, Vec<(i64, String)>> =
        std::collections::HashMap::new();
    for fila in &filas_columna {
        if fila.pk > 0 {
            pk_por_tabla.entry(fila.tabla.clone()).or_default()
                .push((fila.pk, fila.nombre.clone()));
        }
    }
    for pk in pk_por_tabla.values_mut() {
        pk.sort();
    }
    let alias_rowid: std::collections::HashSet<String> = filas_columna.iter()
        .filter(|f| f.pk == 1
            && f.tipo.trim().eq_ignore_ascii_case("INTEGER")
            && pk_por_tabla.get(&f.tabla).map(|pk| pk.len()) == Some(1))
        .map(|f| f.tabla.clone()).collect();
    let columnas: Vec<(String, String, ColumnaEsquema)> = filas_columna
        .into_iter().map(|f| {
            let nullable = !f.notnull
                && !(f.pk > 0 && alias_rowid.contains(&f.tabla));
            (String::new(), f.tabla, ColumnaEsquema {
                nombre: f.nombre,
                tipo: f.tipo,
                nullable,
                clave_primaria: f.pk > 0,
            })
        }).collect();
    // Claves foráneas sin nombre ni esquema (null en el contrato),
    // una fila por par de columnas. Si la referencia no nombra la
    // columna destino, es la clave primaria de la tabla destino en
    // la posición seq; si esa tabla no tiene clave primaria (o ni
    // existe, que SQLite permite declarar), el destino es el rowid.
    let mut stmt = bd.prepare(&format!(
        "SELECT m.name, f.seq, f.\"table\", f.\"from\", f.\"to\" \
         FROM sqlite_master m \
         JOIN pragma_foreign_key_list(m.name) f \
         WHERE m.type = 'table' \
           AND m.name NOT LIKE 'sqlite\\_%' ESCAPE '\\' \
         ORDER BY m.name, f.id, f.seq \
         LIMIT {}", MAX_RELACIONES_ESQUEMA + 1),
    ).map_err(|e| format!("SQLite: {e}"))?;
    let filas = stmt.query_map([], |f| {
        Ok((
            f.get::<_, String>(0)?,
            f.get::<_, i64>(1)?,
            f.get::<_, String>(2)?,
            f.get::<_, String>(3)?,
            f.get::<_, Option<String>>(4)?,
        ))
    }).map_err(|e| format!("SQLite: {e}"))?;
    let mut relaciones: Vec<RelacionBd> = Vec::new();
    for fila in filas {
        let (tabla_o, seq, tabla_d, columna_o, columna_d) =
            fila.map_err(|e| format!("SQLite: {e}"))?;
        let columna_destino = match columna_d {
            Some(nombre) => nombre,
            None => pk_por_tabla.get(&tabla_d)
                .and_then(|pk| usize::try_from(seq).ok()
                    .and_then(|i| pk.get(i)))
                .map(|(_, nombre)| nombre.clone())
                .unwrap_or_else(|| "rowid".to_string()),
        };
        relaciones.push(RelacionBd {
            nombre: None,
            esquema_origen: None,
            tabla_origen: tabla_o,
            columna_origen: columna_o,
            esquema_destino: None,
            tabla_destino: tabla_d,
            columna_destino,
        });
    }
    comprobar_limite(relaciones.len(), MAX_RELACIONES_ESQUEMA, "relaciones")?;
    montar_esquema(tablas, columnas, relaciones)
}

// ---------- Tasks listar_tablas_bd, consultar_tabla_bd y esquema_bd ----------

async fn ejecutar_listar_tablas(conexion: ConexionBd) -> Result<Vec<TablaBd>, String> {
    match conexion.tipo.as_str() {
        "sqlserver" => listar_tablas_sqlserver(&conexion).await,
        _ => {
            // Drivers síncronos: fuera del runtime async para no
            // bloquear el bucle de métricas.
            match tokio::task::spawn_blocking(move || match conexion.tipo.as_str() {
                "postgresql" => listar_tablas_postgresql(&conexion),
                "mysql" => listar_tablas_mysql(&conexion),
                _ => listar_tablas_sqlite(&conexion),
            }).await {
                Ok(r) => r,
                Err(e) => Err(format!("error interno listando las tablas: {e}")),
            }
        }
    }
}

async fn ejecutar_esquema(conexion: ConexionBd) -> Result<EsquemaBd, String> {
    match conexion.tipo.as_str() {
        "sqlserver" => esquema_sqlserver(&conexion).await,
        _ => match tokio::task::spawn_blocking(move || match conexion.tipo.as_str() {
            "postgresql" => esquema_postgresql(&conexion),
            "mysql" => esquema_mysql(&conexion),
            _ => esquema_sqlite(&conexion),
        }).await {
            Ok(r) => r,
            Err(e) => Err(format!("error interno leyendo el esquema: {e}")),
        },
    }
}

async fn ejecutar_consultar_tabla(conexion: ConexionBd, consulta: ConsultaTabla)
    -> Result<ResultadoConsulta, String>
{
    match conexion.tipo.as_str() {
        "sqlserver" => consultar_sqlserver_tabla(&conexion, &consulta).await,
        _ => match tokio::task::spawn_blocking(move || match conexion.tipo.as_str() {
            "postgresql" => consultar_postgresql(&conexion, &consulta),
            "mysql" => consultar_mysql(&conexion, &consulta),
            _ => consultar_sqlite(&conexion, &consulta),
        }).await {
            Ok(r) => r,
            Err(e) => Err(format!("error interno consultando la tabla: {e}")),
        },
    }
}

/// Task listar_tablas_bd: tablas (y vistas) de la base de datos del
/// recurso guardado, con su esquema ("" en SQLite).
pub async fn listar_tablas(conexion: ConexionBd) -> Value {
    let contrasena = conexion.contrasena.clone();
    let tipo = conexion.tipo.clone();
    match tokio::time::timeout(TIMEOUT_TOTAL, ejecutar_listar_tablas(conexion)).await {
        Ok(Ok(tablas)) => {
            println!("Task listar_tablas_bd ({tipo}): {} tablas.", tablas.len());
            json!({ "ok": true, "tablas": tablas.iter().map(|t| json!({
                "nombre": t.nombre, "esquema": t.esquema,
            })).collect::<Vec<_>>() })
        }
        Ok(Err(e)) => {
            eprintln!("Task listar_tablas_bd ({tipo}): falló el listado.");
            respuesta_error_listar(limpiar_error(e, &contrasena))
        }
        Err(_) => {
            eprintln!("Task listar_tablas_bd ({tipo}): tiempo agotado.");
            respuesta_error_listar(limpiar_error(
                "tiempo de espera agotado listando las tablas (8 s)".into(),
                &contrasena))
        }
    }
}

/// Task consultar_tabla_bd: una página de 100 filas de la tabla, de
/// solo lectura, con columnas, total y ordenación validada.
pub async fn consultar_tabla(conexion: ConexionBd, consulta: ConsultaTabla) -> Value {
    let contrasena = conexion.contrasena.clone();
    let tipo = conexion.tipo.clone();
    let pagina = consulta.pagina;
    match tokio::time::timeout(
        TIMEOUT_TOTAL, ejecutar_consultar_tabla(conexion, consulta)).await {
        Ok(Ok(resultado)) => {
            println!("Task consultar_tabla_bd ({tipo}): página {pagina}, \
                      {} filas de {} en total.",
                     resultado.filas.len(), resultado.total);
            json!({
                "ok": true,
                "columnas": resultado.columnas.iter().map(|c| json!({
                    "nombre": c.nombre, "tipo": c.tipo,
                })).collect::<Vec<_>>(),
                "filas": resultado.filas,
                "total": resultado.total,
                "pagina": pagina,
                "por_pagina": POR_PAGINA,
            })
        }
        Ok(Err(e)) => {
            eprintln!("Task consultar_tabla_bd ({tipo}): falló la consulta.");
            respuesta_error_consultar_pagina(pagina, limpiar_error(e, &contrasena))
        }
        Err(_) => {
            eprintln!("Task consultar_tabla_bd ({tipo}): tiempo agotado.");
            respuesta_error_consultar_pagina(pagina, limpiar_error(
                "tiempo de espera agotado consultando la tabla (8 s)".into(),
                &contrasena))
        }
    }
}

/// Task esquema_bd: esquema completo de la base de datos del
/// recurso guardado (tablas/vistas con sus columnas y las
/// relaciones de clave foránea), de solo lectura y con los mismos
/// timeouts que el resto de tasks de base de datos.
pub async fn esquema(conexion: ConexionBd) -> Value {
    let contrasena = conexion.contrasena.clone();
    let tipo = conexion.tipo.clone();
    match tokio::time::timeout(TIMEOUT_TOTAL, ejecutar_esquema(conexion)).await {
        Ok(Ok(esquema)) => {
            println!("Task esquema_bd ({tipo}): {} tablas/vistas, {} relaciones.",
                     esquema.tablas.len(), esquema.relaciones.len());
            json!({
                "ok": true,
                "tablas": esquema.tablas.iter().map(|t| json!({
                    "nombre": t.nombre,
                    "esquema": t.esquema,
                    "tipo": t.tipo,
                    "columnas": t.columnas.iter().map(|c| json!({
                        "nombre": c.nombre,
                        "tipo": c.tipo,
                        "nullable": c.nullable,
                        "clave_primaria": c.clave_primaria,
                    })).collect::<Vec<_>>(),
                })).collect::<Vec<_>>(),
                "relaciones": esquema.relaciones.iter().map(|r| json!({
                    "nombre": r.nombre,
                    "tabla_origen": r.tabla_origen,
                    "esquema_origen": r.esquema_origen,
                    "columna_origen": r.columna_origen,
                    "tabla_destino": r.tabla_destino,
                    "esquema_destino": r.esquema_destino,
                    "columna_destino": r.columna_destino,
                })).collect::<Vec<_>>(),
            })
        }
        Ok(Err(e)) => {
            eprintln!("Task esquema_bd ({tipo}): falló la lectura del esquema.");
            respuesta_error_esquema(limpiar_error(e, &contrasena))
        }
        Err(_) => {
            eprintln!("Task esquema_bd ({tipo}): tiempo agotado.");
            respuesta_error_esquema(limpiar_error(
                "tiempo de espera agotado leyendo el esquema (8 s)".into(),
                &contrasena))
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    fn bd_memoria() -> rusqlite::Connection {
        rusqlite::Connection::open_in_memory().unwrap()
    }

    #[test]
    fn guardar_y_listar_sin_credenciales() {
        let bd = bd_memoria();
        let id = "123e4567-e89b-12d3-a456-426614174000";
        let r = guardar_recurso(&bd, &json!({
            "recurso_id": id,
            "conexion": { "tipo": "postgresql", "nombre": "Principal",
                          "host": "127.0.0.1", "puerto": 5432,
                          "usuario": "farant", "contrasena": "secreto123",
                          "base_datos": "app" }
        }));
        assert_eq!(r, json!({ "ok": true }));
        let lista = listar_recursos(&bd);
        assert_eq!(lista["ok"], true);
        assert_eq!(lista["recursos"][0]["id"], id);
        assert_eq!(lista["recursos"][0]["nombre"], "Principal");
        assert_eq!(lista["recursos"][0]["tipo"], "postgresql");
        assert_eq!(lista["recursos"][0]["base_datos"], "app");
        assert_eq!(lista["recursos"][0]["host"], "127.0.0.1");
        assert_eq!(lista["recursos"][0]["puerto"], 5432);
        let texto = lista.to_string();
        assert!(!texto.contains("secreto123"), "la contraseña no debe salir");
        assert!(!texto.contains("farant"), "el usuario no debe salir");
        // Actualizar el mismo recurso no duplica.
        let r = guardar_recurso(&bd, &json!({
            "recurso_id": id,
            "conexion": { "tipo": "mysql", "nombre": "Principal 2",
                          "host": "db.local", "usuario": "root",
                          "contrasena": "otra", "base_datos": "tienda" }
        }));
        assert_eq!(r["ok"], true);
        let lista = listar_recursos(&bd);
        assert_eq!(lista["recursos"].as_array().unwrap().len(), 1);
        assert_eq!(lista["recursos"][0]["tipo"], "mysql");
        assert_eq!(lista["recursos"][0]["puerto"], 3306);
    }

    #[test]
    fn guardar_rechaza_uuid_invalido_y_tipo_desconocido() {
        let bd = bd_memoria();
        let r = guardar_recurso(&bd, &json!({
            "recurso_id": "no-es-uuid",
            "conexion": { "tipo": "postgresql", "host": "h", "usuario": "u" }
        }));
        assert_eq!(r["ok"], false);
        let r = guardar_recurso(&bd, &json!({
            "recurso_id": "123e4567-e89b-12d3-a456-426614174000",
            "conexion": { "tipo": "oracle", "host": "h", "usuario": "u" }
        }));
        assert_eq!(r["ok"], false);
    }

    #[tokio::test]
    async fn probar_sqlite_fichero_real_y_ausente() {
        let ruta = std::env::temp_dir()
            .join(format!("farant-test-{}.sqlite", std::process::id()));
        let _ = std::fs::remove_file(&ruta);
        {
            let bd = rusqlite::Connection::open(&ruta).unwrap();
            bd.execute_batch("CREATE TABLE t (id INTEGER);").unwrap();
        }
        let r = probar_conexion(&json!({
            "tipo": "sqlite", "ruta": ruta.to_string_lossy()
        })).await;
        assert_eq!(r, json!({ "ok": true, "bases_datos": [] }));
        let r = probar_conexion(&json!({
            "tipo": "sqlite", "ruta": "/no/existe/nada.sqlite"
        })).await;
        assert_eq!(r["ok"], false);
        let _ = std::fs::remove_file(&ruta);
    }

    #[tokio::test]
    async fn probar_postgresql_sin_servidor_error_sin_contrasena() {
        // Puerto cerrado: error claro y sin filtrar la contraseña.
        let r = probar_conexion(&json!({
            "tipo": "postgresql", "host": "127.0.0.1", "puerto": 59999,
            "usuario": "farant", "contrasena": "secreto123"
        })).await;
        assert_eq!(r["ok"], false);
        assert!(!r.to_string().contains("secreto123"));
    }

    // Pruebas contra servidores reales, solo si se lanzan a mano con
    // --ignored y las variables de entorno de cada motor:
    // FARANT_TEST_PG_HOST/PUERTO/USUARIO/CONTRASENA, idem MYSQL y
    // SQLSERVER. Sin variables, se saltan.
    fn conexion_desde_entorno(prefijo: &str, tipo: &str) -> Option<Value> {
        let contrasena = std::env::var(format!("{prefijo}_CONTRASENA")).ok()?;
        Some(json!({
            "tipo": tipo,
            "host": std::env::var(format!("{prefijo}_HOST"))
                .unwrap_or_else(|_| "127.0.0.1".into()),
            "puerto": std::env::var(format!("{prefijo}_PUERTO")).ok()
                .and_then(|p| p.parse::<u16>().ok()),
            "usuario": std::env::var(format!("{prefijo}_USUARIO"))
                .unwrap_or_default(),
            "contrasena": contrasena,
        }))
    }

    #[tokio::test]
    #[ignore]
    async fn probar_postgresql_real() {
        let Some(c) = conexion_desde_entorno("FARANT_TEST_PG", "postgresql")
            else { return };
        let r = probar_conexion(&c).await;
        assert_eq!(r["ok"], true, "respuesta: {r}");
        assert!(r["bases_datos"].as_array().unwrap()
            .iter().any(|b| b == "postgres"));
    }

    #[tokio::test]
    #[ignore]
    async fn probar_mysql_real() {
        let Some(c) = conexion_desde_entorno("FARANT_TEST_MYSQL", "mysql")
            else { return };
        let r = probar_conexion(&c).await;
        assert_eq!(r["ok"], true, "respuesta: {r}");
        assert!(!r["bases_datos"].as_array().unwrap().is_empty());
    }

    #[tokio::test]
    #[ignore]
    async fn probar_sqlserver_real() {
        let Some(c) = conexion_desde_entorno("FARANT_TEST_SQLSERVER", "sqlserver")
            else { return };
        let r = probar_conexion(&c).await;
        assert_eq!(r["ok"], true, "respuesta: {r}");
        assert!(r["bases_datos"].as_array().unwrap()
            .iter().any(|b| b == "master"));
    }
    #[test]
    fn borrar_recurso_es_idempotente() {
        let bd = bd_memoria();
        let id = "123e4567-e89b-12d3-a456-426614174000";
        let r = guardar_recurso(&bd, &json!({
            "recurso_id": id,
            "conexion": { "tipo": "sqlite", "nombre": "Local", "ruta": "/tmp/x.db" }
        }));
        assert_eq!(r["ok"], true, "{r}");
        let r = borrar_recurso(&bd, &json!({ "recurso_id": id }));
        assert_eq!(r["ok"], true, "{r}");
        assert_eq!(listar_recursos(&bd)["recursos"].as_array().unwrap().len(), 0);
        // Borrar otra vez no falla.
        let r = borrar_recurso(&bd, &json!({ "recurso_id": id }));
        assert_eq!(r["ok"], true, "{r}");
        let r = borrar_recurso(&bd, &json!({ "recurso_id": "no-es-uuid" }));
        assert_eq!(r["ok"], false);
    }

    /// Base de datos SQLite temporal real con 250 filas y un recurso
    /// guardado en el SQLite local (en memoria) que apunta a ella.
    fn recurso_sqlite_temporal() -> (rusqlite::Connection, String, std::path::PathBuf) {
        let ruta = std::env::temp_dir().join(format!(
            "farant-test-consulta-{}-{}.sqlite",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        let _ = std::fs::remove_file(&ruta);
        {
            let bd = rusqlite::Connection::open(&ruta).unwrap();
            bd.execute_batch(
                "CREATE TABLE personas (
                    id INTEGER PRIMARY KEY,
                    nombre TEXT,
                    saldo REAL,
                    activo BOOLEAN,
                    datos BLOB,
                    creado TEXT
                 );
                 CREATE TABLE otra (id INTEGER);",
            ).unwrap();
            let mut stmt = bd.prepare(
                "INSERT INTO personas (id, nombre, saldo, activo, datos, creado)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)").unwrap();
            for i in 1..=250i64 {
                let datos: Option<Vec<u8>> = if i == 1 {
                    Some(vec![0xde, 0xad, 0xbe, 0xef])
                } else if i == 2 {
                    Some(vec![0xab; 100])
                } else {
                    None
                };
                stmt.execute(rusqlite::params![
                    i,
                    if i == 3 { None } else { Some(format!("persona-{i:03}")) },
                    i as f64 + 0.5,
                    i % 2,
                    datos,
                    "2026-12-19 16:40:00",
                ]).unwrap();
            }
        }
        let local = bd_memoria();
        let id = "123e4567-e89b-12d3-a456-426614174001".to_string();
        let r = guardar_recurso(&local, &json!({
            "recurso_id": id,
            "conexion": { "tipo": "sqlite", "nombre": "Temporal",
                          "ruta": ruta.to_string_lossy() }
        }));
        assert_eq!(r["ok"], true, "{r}");
        (local, id, ruta)
    }

    async fn consultar(local: &rusqlite::Connection, comando: Value) -> Value {
        let consulta = consulta_desde_json(&comando).unwrap();
        let conexion = cargar_recurso(local, &comando).unwrap();
        consultar_tabla(conexion, consulta).await
    }

    #[tokio::test]
    async fn listar_tablas_sqlite_y_recurso_inexistente() {
        let (local, id, ruta) = recurso_sqlite_temporal();
        let conexion = cargar_recurso(&local, &json!({ "recurso_id": id })).unwrap();
        let r = listar_tablas(conexion).await;
        assert_eq!(r["ok"], true, "{r}");
        assert_eq!(r["tablas"], json!([
            { "nombre": "otra", "esquema": "" },
            { "nombre": "personas", "esquema": "" },
        ]));
        // Recurso que no existe: error claro, sin credenciales.
        let e = match cargar_recurso(&local, &json!({
            "recurso_id": "123e4567-e89b-12d3-a456-426614174099"
        })) {
            Ok(_) => panic!("un recurso inexistente debe dar error"),
            Err(e) => e,
        };
        assert!(e.contains("no existe"), "{e}");
        let _ = std::fs::remove_file(&ruta);
    }

    #[tokio::test]
    async fn consultar_tabla_sqlite_pagina_y_tipos() {
        let (local, id, ruta) = recurso_sqlite_temporal();
        // Primera página: 100 filas, total 250, orden por defecto
        // por la primera columna (id ascendente).
        let r = consultar(&local, json!({
            "recurso_id": id, "tabla": "personas", "esquema": "", "pagina": 1,
        })).await;
        assert_eq!(r["ok"], true, "{r}");
        assert_eq!(r["total"], 250);
        assert_eq!(r["pagina"], 1);
        assert_eq!(r["por_pagina"], 100);
        assert_eq!(r["columnas"][0], json!({ "nombre": "id", "tipo": "INTEGER" }));
        assert_eq!(r["columnas"][1], json!({ "nombre": "nombre", "tipo": "TEXT" }));
        let filas = r["filas"].as_array().unwrap();
        assert_eq!(filas.len(), 100);
        assert_eq!(filas[0][0], 1);
        assert_eq!(filas[0][1], "persona-001");
        assert_eq!(filas[0][2], 1.5);
        assert_eq!(filas[0][3], true);
        assert_eq!(filas[0][4], "0xdeadbeef");
        assert_eq!(filas[0][5], "2026-12-19 16:40:00");
        // Blob largo: hexadecimal truncado con el total.
        assert!(filas[1][4].as_str().unwrap().ends_with("… (100 bytes)"),
                "{}", filas[1][4]);
        assert_eq!(filas[1][3], false);
        // Nulo tal cual.
        assert_eq!(filas[2][1], Value::Null);
        assert_eq!(filas[99][0], 100);
        // Última página: 50 filas.
        let r = consultar(&local, json!({
            "recurso_id": id, "tabla": "personas", "pagina": 3,
        })).await;
        assert_eq!(r["ok"], true, "{r}");
        let filas = r["filas"].as_array().unwrap();
        assert_eq!(filas.len(), 50);
        assert_eq!(filas[0][0], 201);
        assert_eq!(filas[49][0], 250);
        // Página más allá del final: vacía, con el total correcto.
        let r = consultar(&local, json!({
            "recurso_id": id, "tabla": "personas", "pagina": 99,
        })).await;
        assert_eq!(r["ok"], true, "{r}");
        assert_eq!(r["filas"].as_array().unwrap().len(), 0);
        assert_eq!(r["total"], 250);
        let _ = std::fs::remove_file(&ruta);
    }

    #[tokio::test]
    async fn consultar_tabla_sqlite_orden_asc_y_desc() {
        let (local, id, ruta) = recurso_sqlite_temporal();
        let r = consultar(&local, json!({
            "recurso_id": id, "tabla": "personas", "pagina": 1,
            "orden_columna": "nombre", "orden_direccion": "desc",
        })).await;
        assert_eq!(r["ok"], true, "{r}");
        let filas = r["filas"].as_array().unwrap();
        assert_eq!(filas[0][1], "persona-250");
        assert_eq!(filas[99][1], "persona-151");
        let r = consultar(&local, json!({
            "recurso_id": id, "tabla": "personas", "pagina": 1,
            "orden_columna": "id", "orden_direccion": "asc",
        })).await;
        assert_eq!(r["filas"][0][0], 1);
        let r = consultar(&local, json!({
            "recurso_id": id, "tabla": "personas", "pagina": 1,
            "orden_columna": "id", "orden_direccion": "desc",
        })).await;
        assert_eq!(r["filas"][0][0], 250);
        assert_eq!(r["filas"][99][0], 151);
        let _ = std::fs::remove_file(&ruta);
    }

    #[tokio::test]
    async fn consultar_tabla_rechaza_tabla_y_columna_invalidas() {
        let (local, id, ruta) = recurso_sqlite_temporal();
        // Tabla inexistente y tabla con inyección: rechazadas contra
        // el catálogo, sin ejecutar nada.
        for tabla in ["no_existe", "personas; DROP TABLE personas",
                      "personas\" OR \"1\"=\"1"] {
            let r = consultar(&local, json!({
                "recurso_id": id, "tabla": tabla, "pagina": 1,
            })).await;
            assert_eq!(r["ok"], false, "{tabla}: {r}");
            assert!(r["error"].as_str().unwrap().contains("no existe"), "{r}");
        }
        // Columna de orden inexistente o con inyección.
        for columna in ["no_existe", "id; DROP TABLE personas", "id DESC"] {
            let r = consultar(&local, json!({
                "recurso_id": id, "tabla": "personas", "pagina": 1,
                "orden_columna": columna, "orden_direccion": "asc",
            })).await;
            assert_eq!(r["ok"], false, "{columna}: {r}");
            assert!(r["error"].as_str().unwrap().contains("no existe"), "{r}");
        }
        // La tabla sigue ahí y completa tras los intentos.
        let r = consultar(&local, json!({
            "recurso_id": id, "tabla": "personas", "pagina": 1,
        })).await;
        assert_eq!(r["ok"], true, "{r}");
        assert_eq!(r["total"], 250);
        let _ = std::fs::remove_file(&ruta);
    }

    #[test]
    fn consulta_parametros_invalidos() {
        assert!(consulta_desde_json(&json!({ "tabla": "t", "pagina": 0 })).is_err());
        assert!(consulta_desde_json(&json!({ "tabla": "t", "pagina": -1 })).is_err());
        assert!(consulta_desde_json(&json!({ "tabla": "t", "pagina": "x" })).is_err());
        assert!(consulta_desde_json(&json!({ "pagina": 1 })).is_err());
        assert!(consulta_desde_json(&json!({
            "tabla": "t", "orden_columna": "id",
            "orden_direccion": "asc; DROP TABLE t",
        })).is_err());
        let c = consulta_desde_json(&json!({ "tabla": "t" })).unwrap();
        assert_eq!(c.pagina, 1);
        assert_eq!(c.orden_direccion, "asc");
        assert!(c.orden_columna.is_none());
    }

    #[test]
    fn citar_identificadores_por_dialecto() {
        assert_eq!(citar_identificador("postgresql", "mi\"tabla"), "\"mi\"\"tabla\"");
        assert_eq!(citar_identificador("sqlite", "personas"), "\"personas\"");
        assert_eq!(citar_identificador("mysql", "mi`tabla"), "`mi``tabla`");
        assert_eq!(citar_identificador("sqlserver", "mi]tabla"), "[mi]]tabla]");
    }

    #[test]
    fn resolver_tabla_esquemas() {
        let tablas = vec![
            TablaBd { nombre: "pedidos".into(), esquema: "public".into(), tipo: "tabla".into() },
            TablaBd { nombre: "pedidos".into(), esquema: "archivo".into(), tipo: "tabla".into() },
            TablaBd { nombre: "clientes".into(), esquema: "public".into(), tipo: "tabla".into() },
        ];
        // Único sin esquema, y con esquema exacto.
        assert_eq!(resolver_tabla("postgresql", &tablas, "", "clientes")
                   .unwrap().esquema, "public");
        assert_eq!(resolver_tabla("postgresql", &tablas, "archivo", "pedidos")
                   .unwrap().esquema, "archivo");
        // Ambiguo sin esquema y pareja inexistente.
        assert!(resolver_tabla("postgresql", &tablas, "", "pedidos").is_err());
        assert!(resolver_tabla("postgresql", &tablas, "public", "no_existe").is_err());
        assert!(resolver_tabla("postgresql", &tablas, "otro", "clientes").is_err());
    }

    #[test]
    fn blob_truncado_y_reales_especiales() {
        assert_eq!(blob_a_string(&[0xde, 0xad], Some(2)), json!("0xdead"));
        let largo = blob_a_string(&vec![0xab; 65], None);
        assert!(largo.as_str().unwrap().ends_with("… (truncado)"), "{largo}");
        assert_eq!(real_a_json(1.5), json!(1.5));
        assert_eq!(real_a_json(f64::NAN), json!("NaN"));
        assert_eq!(real_a_json(f64::INFINITY), json!("Infinity"));
    }

    #[test]
    fn valor_mysql_tipos() {
        let col = |tipo: &str, base: &str| ColumnaBd {
            nombre: "c".into(), tipo: tipo.into(), tipo_base: base.into(),
        };
        assert_eq!(valor_mysql(mysql::Value::Int(1), &col("tinyint(1)", "tinyint")),
                   json!(true));
        assert_eq!(valor_mysql(mysql::Value::Int(2), &col("tinyint(1)", "tinyint")),
                   json!(2));
        assert_eq!(valor_mysql(mysql::Value::Bytes(vec![1]), &col("bit(1)", "bit")),
                   json!(true));
        // Decimal como texto, sin perder precisión.
        assert_eq!(valor_mysql(
            mysql::Value::Bytes(b"12345678901234567890.10".to_vec()),
            &col("decimal(22,2)", "decimal")),
            json!("12345678901234567890.10"));
        assert_eq!(valor_mysql(
            mysql::Value::Date(2026, 12, 19, 16, 40, 5, 123000),
            &col("datetime", "datetime")),
            json!("2026-12-19 16:40:05.123"));
        assert_eq!(valor_mysql(
            mysql::Value::Date(2026, 12, 19, 0, 0, 0, 0), &col("date", "date")),
            json!("2026-12-19"));
    }

    #[tokio::test]
    async fn esquema_sqlite_completo() {
        let ruta = std::env::temp_dir().join(format!(
            "farant-test-esquema-{}-{}.sqlite",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        let _ = std::fs::remove_file(&ruta);
        {
            let bd = rusqlite::Connection::open(&ruta).unwrap();
            bd.execute_batch(
                "CREATE TABLE padre (
                    a INTEGER, b TEXT NOT NULL, importe REAL,
                    PRIMARY KEY (b, a));
                 CREATE TABLE hijo (
                    id INTEGER PRIMARY KEY, nombre TEXT NOT NULL,
                    padre_b TEXT, padre_a INTEGER,
                    FOREIGN KEY (padre_b, padre_a) REFERENCES padre);
                 CREATE TABLE simple (
                    id INTEGER PRIMARY KEY, codigo TEXT UNIQUE);
                 CREATE TABLE enlace (
                    id INTEGER PRIMARY KEY,
                    simple_id INTEGER REFERENCES simple(id),
                    padre_a INTEGER, padre_b TEXT,
                    FOREIGN KEY (padre_a, padre_b) REFERENCES padre(a, b));
                 CREATE TABLE sinpk (valor TEXT);
                 CREATE TABLE huerfana (
                    id INTEGER PRIMARY KEY,
                    ref_id INTEGER REFERENCES sinpk,
                    ext_id INTEGER REFERENCES no_existe(id));
                 CREATE VIEW v_hijo AS SELECT id, nombre FROM hijo;",
            ).unwrap();
        }
        let local = bd_memoria();
        let id = "123e4567-e89b-12d3-a456-426614174003";
        let r = guardar_recurso(&local, &json!({
            "recurso_id": id,
            "conexion": { "tipo": "sqlite", "nombre": "Esquema",
                          "ruta": ruta.to_string_lossy() }
        }));
        assert_eq!(r["ok"], true, "{r}");
        let conexion = cargar_recurso(&local, &json!({ "recurso_id": id })).unwrap();
        let r = esquema(conexion).await;
        assert_eq!(r["ok"], true, "{r}");
        // Todas las tablas y la vista, sin esquema (null en SQLite).
        let nombres: Vec<&str> = r["tablas"].as_array().unwrap().iter()
            .map(|t| t["nombre"].as_str().unwrap()).collect();
        assert_eq!(nombres, ["enlace", "hijo", "huerfana", "padre",
                             "simple", "sinpk", "v_hijo"]);
        for tabla in r["tablas"].as_array().unwrap() {
            assert_eq!(tabla["esquema"], Value::Null, "{tabla}");
            assert_eq!(tabla["tipo"],
                       if tabla["nombre"] == "v_hijo" { "vista" } else { "tabla" });
        }
        let tabla = |nombre: &str| r["tablas"].as_array().unwrap().iter()
            .find(|t| t["nombre"] == nombre).unwrap().clone();
        // Clave primaria compuesta: ambas columnas marcadas; «a» es
        // nullable según el catálogo (SQLite lo admite en claves
        // compuestas de tablas rowid) y «b» no.
        assert_eq!(tabla("padre")["columnas"], json!([
            { "nombre": "a", "tipo": "INTEGER", "nullable": true,
              "clave_primaria": true },
            { "nombre": "b", "tipo": "TEXT", "nullable": false,
              "clave_primaria": true },
            { "nombre": "importe", "tipo": "REAL", "nullable": true,
              "clave_primaria": false },
        ]));
        // INTEGER PRIMARY KEY es alias del rowid: no nullable aunque
        // pragma diga notnull = 0.
        assert_eq!(tabla("hijo")["columnas"][0], json!(
            { "nombre": "id", "tipo": "INTEGER", "nullable": false,
              "clave_primaria": true }));
        assert_eq!(tabla("hijo")["columnas"][1], json!(
            { "nombre": "nombre", "tipo": "TEXT", "nullable": false,
              "clave_primaria": false }));
        // La vista trae sus columnas, sin clave primaria.
        assert_eq!(tabla("v_hijo")["columnas"], json!([
            { "nombre": "id", "tipo": "INTEGER", "nullable": true,
              "clave_primaria": false },
            { "nombre": "nombre", "tipo": "TEXT", "nullable": true,
              "clave_primaria": false },
        ]));
        // Relaciones: una fila por par, sin nombre ni esquemas; la
        // compuesta implícita se resuelve contra la clave primaria
        // destino en su orden (b, a), la explícita tal cual, la que
        // apunta a una tabla sin clave primaria va al rowid y la que
        // apunta a una tabla inexistente se conserva.
        let mut relaciones: Vec<Value> =
            r["relaciones"].as_array().unwrap().clone();
        relaciones.sort_by_key(|rel| rel.to_string());
        let mut esperadas = vec![
            json!({ "nombre": null, "tabla_origen": "hijo",
                    "esquema_origen": null, "columna_origen": "padre_b",
                    "tabla_destino": "padre", "esquema_destino": null,
                    "columna_destino": "b" }),
            json!({ "nombre": null, "tabla_origen": "hijo",
                    "esquema_origen": null, "columna_origen": "padre_a",
                    "tabla_destino": "padre", "esquema_destino": null,
                    "columna_destino": "a" }),
            json!({ "nombre": null, "tabla_origen": "enlace",
                    "esquema_origen": null, "columna_origen": "simple_id",
                    "tabla_destino": "simple", "esquema_destino": null,
                    "columna_destino": "id" }),
            json!({ "nombre": null, "tabla_origen": "enlace",
                    "esquema_origen": null, "columna_origen": "padre_a",
                    "tabla_destino": "padre", "esquema_destino": null,
                    "columna_destino": "a" }),
            json!({ "nombre": null, "tabla_origen": "enlace",
                    "esquema_origen": null, "columna_origen": "padre_b",
                    "tabla_destino": "padre", "esquema_destino": null,
                    "columna_destino": "b" }),
            json!({ "nombre": null, "tabla_origen": "huerfana",
                    "esquema_origen": null, "columna_origen": "ref_id",
                    "tabla_destino": "sinpk", "esquema_destino": null,
                    "columna_destino": "rowid" }),
            json!({ "nombre": null, "tabla_origen": "huerfana",
                    "esquema_origen": null, "columna_origen": "ext_id",
                    "tabla_destino": "no_existe", "esquema_destino": null,
                    "columna_destino": "id" }),
        ];
        esperadas.sort_by_key(|rel| rel.to_string());
        assert_eq!(relaciones, esperadas);
        // Recurso inexistente: la respuesta de error lleva las dos
        // listas vacías.
        let e = match cargar_recurso(&local, &json!({
            "recurso_id": "123e4567-e89b-12d3-a456-426614174099"
        })) {
            Ok(_) => panic!("un recurso inexistente debe dar error"),
            Err(e) => e,
        };
        let r = respuesta_error_esquema(e);
        assert_eq!(r["ok"], false);
        assert_eq!(r["tablas"], json!([]));
        assert_eq!(r["relaciones"], json!([]));
        let _ = std::fs::remove_file(&ruta);
    }

    #[test]
    fn montar_esquema_limites_y_origen_desconocido() {
        let tabla = |nombre: String| TablaBd {
            nombre, esquema: "public".into(), tipo: "tabla".into(),
        };
        let columna = |nombre: String| ColumnaEsquema {
            nombre, tipo: "integer".into(),
            nullable: true, clave_primaria: false,
        };
        let relacion = |origen: &str, destino: &str| RelacionBd {
            nombre: Some("fk".into()),
            tabla_origen: origen.into(),
            esquema_origen: Some("public".into()),
            columna_origen: "id".into(),
            tabla_destino: destino.into(),
            esquema_destino: Some("public".into()),
            columna_destino: "id".into(),
        };
        // Superar cualquier límite es un error claro, no un truncado.
        let muchas_tablas: Vec<TablaBd> = (0..=MAX_TABLAS_ESQUEMA)
            .map(|i| tabla(format!("t{i}"))).collect();
        let e = montar_esquema(muchas_tablas, Vec::new(), Vec::new())
            .err().unwrap();
        assert!(e.contains("límite") && e.contains("truncado"), "{e}");
        let muchas_columnas: Vec<(String, String, ColumnaEsquema)> =
            (0..=MAX_COLUMNAS_ESQUEMA)
                .map(|i| ("public".into(), "t".into(), columna(format!("c{i}"))))
                .collect();
        let e = montar_esquema(vec![tabla("t".into())], muchas_columnas, Vec::new())
            .err().unwrap();
        assert!(e.contains("límite") && e.contains("truncado"), "{e}");
        let muchas_relaciones: Vec<RelacionBd> = (0..=MAX_RELACIONES_ESQUEMA)
            .map(|_| relacion("t", "t")).collect();
        let e = montar_esquema(vec![tabla("t".into())], Vec::new(),
                               muchas_relaciones).err().unwrap();
        assert!(e.contains("límite") && e.contains("truncado"), "{e}");
        // Columna o relación con origen no listado: error explícito.
        let e = montar_esquema(
            vec![tabla("t".into())],
            vec![("public".into(), "otra".into(), columna("id".into()))],
            Vec::new()).err().unwrap();
        assert!(e.contains("no listada"), "{e}");
        let e = montar_esquema(vec![tabla("t".into())], Vec::new(),
                               vec![relacion("otra", "t")]).err().unwrap();
        assert!(e.contains("no listada"), "{e}");
        // El destino sí puede quedar fuera de la lista.
        let esquema = montar_esquema(vec![tabla("t".into())], Vec::new(),
                                     vec![relacion("t", "fuera")]).unwrap();
        assert_eq!(esquema.relaciones.len(), 1);
        assert_eq!(esquema.tablas[0].esquema.as_deref(), Some("public"));
    }

    #[test]
    fn formato_tipos_esquema() {
        assert_eq!(formato_tipo_postgresql(
            "character varying", "varchar", Some(2), None, None),
            "character varying(2)");
        assert_eq!(formato_tipo_postgresql(
            "numeric", "numeric", None, Some(10), Some(2)), "numeric(10,2)");
        assert_eq!(formato_tipo_postgresql(
            "ARRAY", "_int4", None, None, None), "integer[]");
        assert_eq!(formato_tipo_postgresql(
            "ARRAY", "_text", None, None, None), "text[]");
        assert_eq!(formato_tipo_sqlserver("nvarchar", "nvarchar", 100, 0, 0),
                   "nvarchar(50)");
        assert_eq!(formato_tipo_sqlserver("varchar", "varchar", -1, 0, 0),
                   "varchar(max)");
        assert_eq!(formato_tipo_sqlserver("decimal", "decimal", 9, 10, 2),
                   "decimal(10,2)");
        assert_eq!(formato_tipo_sqlserver("mi_alias", "int", 4, 10, 0),
                   "mi_alias");
        assert_eq!(tipo_tabla("VIEW"), "vista");
        assert_eq!(tipo_tabla("V "), "vista");
        assert_eq!(tipo_tabla("BASE TABLE"), "tabla");
        assert_eq!(tipo_tabla("table"), "tabla");
    }

    // Listado, consulta y esquema contra servidores reales, solo a
    // mano con --ignored y FARANT_TEST_<MOTOR>_CONTRASENA +
    // _BASE_DATOS (y _HOST/_PUERTO/_USUARIO si no son los de por
    // defecto). Consulta la tabla de _TABLA/_ESQUEMA si se indican;
    // si no, la primera del listado.
    async fn listar_tablas_real(prefijo: &str, tipo: &str) {
        let Some(mut conexion_json) = conexion_desde_entorno(prefijo, tipo)
            else { return };
        let Ok(base_datos) = std::env::var(format!("{prefijo}_BASE_DATOS"))
            else { return };
        conexion_json["base_datos"] = json!(base_datos);
        let contrasena = conexion_json["contrasena"].as_str()
            .unwrap_or_default().to_string();
        let local = bd_memoria();
        let id = "123e4567-e89b-12d3-a456-426614174002";
        let r = guardar_recurso(&local, &json!({
            "recurso_id": id, "conexion": conexion_json,
        }));
        assert_eq!(r["ok"], true, "{r}");
        let conexion = cargar_recurso(&local, &json!({ "recurso_id": id })).unwrap();
        let r = listar_tablas(conexion).await;
        assert_eq!(r["ok"], true, "respuesta: {r}");
        let tablas = r["tablas"].as_array().unwrap();
        println!("tablas ({tipo}): {tablas:?}");
        let (tabla, esquema) = match std::env::var(format!("{prefijo}_TABLA")) {
            Ok(t) => (t, std::env::var(format!("{prefijo}_ESQUEMA"))
                      .unwrap_or_default()),
            Err(_) => match tablas.first() {
                Some(t) => (t["nombre"].as_str().unwrap().to_string(),
                            t["esquema"].as_str().unwrap().to_string()),
                None => return,
            },
        };
        let r = consultar(&local, json!({
            "recurso_id": id, "tabla": tabla, "esquema": esquema, "pagina": 1,
        })).await;
        assert_eq!(r["ok"], true, "respuesta: {r}");
        assert_eq!(r["por_pagina"], 100);
        let total = r["total"].as_u64().unwrap();
        assert_eq!(r["filas"].as_array().unwrap().len() as u64, total.min(100));
        println!("consulta ({tipo}) {esquema}.{tabla}: columnas={} total={total} \
                  primera_fila={}", r["columnas"], r["filas"][0]);
        // Esquema completo: las mismas tablas/vistas que el listado,
        // cada una con sus columnas, y las relaciones; sin que la
        // contraseña aparezca en la respuesta.
        let conexion = cargar_recurso(&local, &json!({ "recurso_id": id })).unwrap();
        // super:: porque «esquema» local es el esquema de la tabla.
        let r = super::esquema(conexion).await;
        assert_eq!(r["ok"], true, "respuesta: {r}");
        if !contrasena.is_empty() {
            assert!(!r.to_string().contains(&contrasena),
                    "la contraseña no debe salir en esquema_bd");
        }
        let tablas_esquema = r["tablas"].as_array().unwrap();
        assert_eq!(tablas_esquema.len(), tablas.len(),
                   "esquema_bd debe listar lo mismo que listar_tablas_bd: {r}");
        for (listada, en_esquema) in tablas.iter().zip(tablas_esquema) {
            assert_eq!(en_esquema["nombre"], listada["nombre"]);
            assert_eq!(en_esquema["esquema"], listada["esquema"]);
            assert!(matches!(en_esquema["tipo"].as_str(),
                             Some("tabla") | Some("vista")), "{en_esquema}");
            for columna in en_esquema["columnas"].as_array().unwrap() {
                assert!(columna["nombre"].is_string(), "{columna}");
                assert!(columna["tipo"].is_string(), "{columna}");
                assert!(columna["nullable"].is_boolean(), "{columna}");
                assert!(columna["clave_primaria"].is_boolean(), "{columna}");
            }
        }
        for relacion in r["relaciones"].as_array().unwrap() {
            for campo in ["tabla_origen", "columna_origen",
                          "tabla_destino", "columna_destino"] {
                assert!(relacion[campo].is_string(), "{relacion}");
            }
        }
        println!("esquema ({tipo}): {} tablas/vistas, {} relaciones: {}",
                 tablas_esquema.len(),
                 r["relaciones"].as_array().unwrap().len(),
                 serde_json::to_string_pretty(&r).unwrap());
    }

    #[tokio::test]
    #[ignore]
    async fn listar_tablas_postgresql_real() {
        listar_tablas_real("FARANT_TEST_PG", "postgresql").await;
    }

    #[tokio::test]
    #[ignore]
    async fn listar_tablas_mysql_real() {
        listar_tablas_real("FARANT_TEST_MYSQL", "mysql").await;
    }

    #[tokio::test]
    #[ignore]
    async fn listar_tablas_sqlserver_real() {
        listar_tablas_real("FARANT_TEST_SQLSERVER", "sqlserver").await;
    }
}
