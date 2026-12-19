# Auto-update del agente — diseño

Objetivo: que el agente se actualice solo sin dejar el servidor sin
monitorizar y sin que un fallo de la versión nueva deje el servidor
a ciegas.

## Principio (corrección de David, 18 dic 2026)

El agente antiguo no sabe que es el antiguo: no se para, no espera y
no hace nada distinto. Las dos versiones funcionan como siempre, cada
una envía su monitorización cada 10 segundos y mantiene su petición
persistente de escucha. La diferencia está en el centro:

- El centro detecta que tiene dos conexiones para un solo servidor,
  cada una con su versión.
- Prioriza siempre la versión más elevada: sus métricas, servicios y
  aplicaciones mandan en el estado; los de la otra se aceptan pero no
  pisan nada.
- Los tasks y comandos van solo a la conexión de la versión más
  alta. Si esa cae, pasan a la siguiente sin que ninguna note nada.
- El servidor está activo si al menos una conexión vive; error solo
  si caen todas.
- La interfaz muestra las versiones conectadas («agentes 0.5.9 +
  0.5.8») mientras coexisten.

Así el mecanismo no es sensible a bugs de coordinación entre
versiones: no hay fichero de estado compartido ni relevo local (el
relevo con `activo.json` de la 0.5.8 se retiró en la 0.5.9). El
histórico SQLite local se abre en WAL con espera ante bloqueos para
que las dos versiones escriban sin pelearse.

## Servicios versionados (desde 0.5.8)

- El servicio lleva la versión en el nombre:
  - Windows: `FarantAgent-<version>` (visible «Farant Agent <version>»).
  - Linux: `farant-agent-<version>.service`.
  - El ejecutable vive donde el usuario puso el primero (corrección
    de David, 19 dic 2026, desde 0.7.10): el instalador no lo copia
    a ninguna carpeta y el auto-update descarga la nueva versión
    junto a la actual, para que el usuario vea en qué versión está
    y pueda borrarla a mano. Antes de 0.7.10 se copiaba solo a
    `ProgramData\Farant\bin` (Windows) o `/usr/local/bin` (Linux);
    esa carpeta legada solo se consulta para desinstalar versiones
    viejas, nunca para instalar.
- Al instalar, el servicio antiguo sin versión (`FarantAgent` /
  `farant-agent`) se para y se borra: migración automática. Otros
  servicios versionados se quedan corriendo.
- `--uninstall` para y borra el servicio sin versión y todos los
  versionados. La configuración y el histórico local se conservan.

## Paso siguiente (sin implementar)

1. El centro publica la última versión del agente (versión + URL +
   hash) y el agente lo comprueba en cada ciclo o por comando. Como
   los comandos solo llegan a la versión más alta, solo ella inicia
   la actualización.
2. Descarga el ejecutable nuevo junto al actual, en la carpeta del usuario,
   verifica el hash (y firma cuando haya certificado) y crea/arranca
   el servicio de la versión nueva.
3. La nueva conecta y el centro empieza a priorizarla sola; la
   anterior sigue corriendo como red de seguridad.
4. Tras un periodo sana de la nueva (conexión estable X minutos), se
   para y borra el servicio antiguo y su ejecutable. Si la nueva
   falla y deja de conectar, el centro vuelve a priorizar la
   anterior automáticamente y se marca la versión como mala para no
   reintentar en bucle.
5. Limpieza: nunca más de dos versiones instaladas.

## Auto-update lanzado desde el panel de soporte (0.7.2)

Implementado: desde support.farant.es (solo administrator) se lanza
por servidor o a todos la orden de actualizar a una versión o
desinstalar una versión. La orden vive en `ordenes_agente` y el centro
la entrega como task (`actualizar_agente` / `desinstalar_agente`) a la
conexión prioritaria. Actualizar lleva enlace de descarga y checksum
SHA-256: el agente descarga, verifica y solo si coincide ejecuta el
nuevo ejecutable para instalar su servicio; la versión anterior sigue
corriendo sin notar nada. Desinstalar ejecuta `--uninstall` con el
ejecutable de esa versión y después lo borra (si es la propia, un
auxiliar desacoplado lo hace tras responder). Flujo: probar una
versión en algunos servidores, instalarla en todos y, tras un tiempo
de gracia, borrar la antigua en todos. Requiere agente >= 0.7.2 en el
servidor para recibir la orden.

## Desinstalación sin residuos en Linux (0.7.11)

En Linux una versión vieja podía vivir a la vez en la carpeta donde
el usuario puso el ejecutable y en `/usr/local/bin` (antes de 0.7.10
se copiaba sola), y al borrarla solo desaparecía una copia. Desde
0.7.11 el agente registra en `ejecutables.json` (carpeta de datos)
dónde vive cada versión al arrancar/actualizar, y al desinstalar
borra todas las copias conocidas (servicio, registro, carpeta del
usuario y legada) con reintentos; si el ejecutable ya no está,
quita el servicio directamente en vez de responder «no instalada».
