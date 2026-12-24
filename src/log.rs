// Log del agente a fichero, con rotación diaria y borrado a los
// 7 días. En Windows el servicio no tiene consola y la salida se
// perdía; en Linux el journal la guarda, pero el fichero deja el
// mismo rastro en los dos sistemas y junto al resto de datos.
//
// Se captura la salida estándar y de errores con una tubería: un
// hilo la reparte entre la salida original (consola/journal) y el
// fichero del día en <carpeta de datos>/logs/agente-AAAA-MM-DD.log.
// Así también quedan los panics. Si algo falla al montar la
// captura, el agente sigue con su salida normal: el log nunca debe
// tumbar la monitorización.
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};

const DIAS_CONSERVAR: i64 = 7;
const MAX_BYTES_FICHERO: u64 = 10 * 1024 * 1024;

fn carpeta_logs() -> PathBuf {
    crate::carpeta_datos().join("logs")
}

fn nombre_fichero(fecha: chrono::NaiveDate) -> String {
    format!("agente-{}.log", fecha.format("%Y-%m-%d"))
}

/// Borra los ficheros de log de más de DIAS_CONSERVAR días. La fecha
/// manda en el nombre; un fichero sin fecha válida se juzga por su
/// fecha de modificación.
fn limpiar_antiguos(carpeta: &Path, hoy: chrono::NaiveDate) {
    let Ok(entradas) = std::fs::read_dir(carpeta) else { return };
    for entrada in entradas.flatten() {
        let nombre = entrada.file_name().to_string_lossy().to_string();
        if !nombre.starts_with("agente-") || !nombre.contains(".log") {
            continue;
        }
        let fecha_nombre = nombre
            .strip_prefix("agente-")
            .and_then(|resto| resto.get(..10))
            .and_then(|f| chrono::NaiveDate::parse_from_str(f, "%Y-%m-%d").ok());
        let antigua = match fecha_nombre {
            Some(fecha) => (hoy - fecha).num_days() > DIAS_CONSERVAR,
            None => entrada.metadata()
                .and_then(|m| m.modified()).ok()
                .and_then(|t| t.elapsed().ok())
                .map(|e| e.as_secs() > (DIAS_CONSERVAR as u64) * 86_400)
                .unwrap_or(false),
        };
        if antigua {
            let _ = std::fs::remove_file(entrada.path());
        }
    }
}

/// Hilo repartidor: lee líneas de la tubería y las escribe en la
/// salida original y en el fichero del día, rotando al cambiar de
/// día o al pasar el tamaño máximo.
fn repartir(lector: Box<dyn Read + Send>, original: Option<std::fs::File>) {
    let carpeta = carpeta_logs();
    let _ = std::fs::create_dir_all(&carpeta);
    let mut original = original;
    let mut fichero: Option<(chrono::NaiveDate, std::fs::File, u64)> = None;
    for linea in BufReader::new(lector).lines() {
        let Ok(linea) = linea else { break };
        if let Some(salida) = original.as_mut() {
            let _ = writeln!(salida, "{linea}");
            let _ = salida.flush();
        }
        let hoy = chrono::Local::now().date_naive();
        let rotar = match &fichero {
            None => true,
            Some((fecha, _, bytes)) => *fecha != hoy || *bytes > MAX_BYTES_FICHERO,
        };
        if rotar {
            if let Some((fecha, _, bytes)) = &fichero {
                if *fecha == hoy && *bytes > MAX_BYTES_FICHERO {
                    // Mismo día y lleno: se aparta con la hora y se
                    // empieza uno nuevo con el nombre del día.
                    let apartado = carpeta.join(format!(
                        "agente-{}-{}.log", hoy.format("%Y-%m-%d"),
                        chrono::Local::now().format("%H%M%S")));
                    let _ = std::fs::rename(
                        carpeta.join(nombre_fichero(hoy)), apartado);
                }
            }
            limpiar_antiguos(&carpeta, hoy);
            fichero = std::fs::OpenOptions::new()
                .create(true).append(true)
                .open(carpeta.join(nombre_fichero(hoy)))
                .ok()
                .map(|f| {
                    let bytes = f.metadata().map(|m| m.len()).unwrap_or(0);
                    (hoy, f, bytes)
                });
        }
        if let Some((_, f, bytes)) = fichero.as_mut() {
            let marca = chrono::Local::now().format("%H:%M:%S");
            if writeln!(f, "[{marca}] {linea}").is_ok() {
                *bytes += linea.len() as u64 + 12;
                let _ = f.flush();
            }
        }
    }
}

/// Monta la captura de salida. Solo en el bucle del agente: el
/// instalador y el desinstalador hablan por consola como siempre.
pub fn iniciar() {
    #[cfg(unix)]
    {
        use std::os::unix::io::FromRawFd;
        unsafe {
            let mut tuberia = [0i32; 2];
            if libc::pipe(tuberia.as_mut_ptr()) != 0 { return; }
            let original_fd = libc::dup(1);
            if libc::dup2(tuberia[1], 1) < 0 || libc::dup2(tuberia[1], 2) < 0 {
                return;
            }
            libc::close(tuberia[1]);
            let lector = std::fs::File::from_raw_fd(tuberia[0]);
            let original = if original_fd >= 0 {
                Some(std::fs::File::from_raw_fd(original_fd))
            } else { None };
            std::thread::spawn(move || repartir(Box::new(lector), original));
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::FromRawHandle;
        type Handle = *mut std::ffi::c_void;
        extern "system" {
            fn CreatePipe(
                lectura: *mut Handle, escritura: *mut Handle,
                atributos: *mut std::ffi::c_void, tamano: u32) -> i32;
            fn GetStdHandle(tipo: i32) -> Handle;
            fn SetStdHandle(tipo: i32, handle: Handle) -> i32;
            fn DuplicateHandle(
                proceso_origen: Handle, origen: Handle,
                proceso_destino: Handle, destino: *mut Handle,
                acceso: u32, hereda: i32, opciones: u32) -> i32;
            fn GetCurrentProcess() -> Handle;
        }
        const STD_OUTPUT_HANDLE: i32 = -11;
        const STD_ERROR_HANDLE: i32 = -12;
        const DUPLICATE_SAME_ACCESS: u32 = 0x2;
        unsafe {
            let mut lectura: Handle = std::ptr::null_mut();
            let mut escritura: Handle = std::ptr::null_mut();
            if CreatePipe(&mut lectura, &mut escritura,
                          std::ptr::null_mut(), 0) == 0 {
                return;
            }
            let original_handle = GetStdHandle(STD_OUTPUT_HANDLE);
            let mut original_copia: Handle = std::ptr::null_mut();
            let original = if !original_handle.is_null()
                && DuplicateHandle(GetCurrentProcess(), original_handle,
                                   GetCurrentProcess(), &mut original_copia,
                                   0, 0, DUPLICATE_SAME_ACCESS) != 0 {
                Some(std::fs::File::from_raw_handle(original_copia))
            } else { None };
            if SetStdHandle(STD_OUTPUT_HANDLE, escritura) == 0
                || SetStdHandle(STD_ERROR_HANDLE, escritura) == 0 {
                return;
            }
            let lector = std::fs::File::from_raw_handle(lectura);
            std::thread::spawn(move || repartir(Box::new(lector), original));
        }
    }
    println!("Log a fichero en {} (rotación diaria, se borra a los {} días).",
             carpeta_logs().display(), DIAS_CONSERVAR);
}

#[cfg(test)]
mod pruebas {
    use super::*;

    #[test]
    fn limpia_logs_de_mas_de_siete_dias() {
        let carpeta = std::env::temp_dir()
            .join(format!("farant-log-prueba-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&carpeta);
        let hoy = chrono::NaiveDate::from_ymd_opt(2026, 12, 24).unwrap();
        for nombre in ["agente-2026-12-24.log", "agente-2026-12-17.log",
                       "agente-2026-12-16.log", "agente-2026-12-01-120000.log",
                       "otro.log"] {
            std::fs::write(carpeta.join(nombre), "x").unwrap();
        }
        limpiar_antiguos(&carpeta, hoy);
        assert!(carpeta.join("agente-2026-12-24.log").exists());
        assert!(carpeta.join("agente-2026-12-17.log").exists());
        assert!(!carpeta.join("agente-2026-12-16.log").exists());
        assert!(!carpeta.join("agente-2026-12-01-120000.log").exists());
        assert!(carpeta.join("otro.log").exists());
        let _ = std::fs::remove_dir_all(&carpeta);
    }
}
