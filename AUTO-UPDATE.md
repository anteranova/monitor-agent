# Auto-update del agente — diseño

Objetivo: que el agente se actualice solo sin dejar el servidor sin
monitorizar y con rollback automático si la versión nueva falla.

## Paso 1 (hecho, 0.5.8): servicios versionados y relevo

- El servicio lleva la versión en el nombre:
  - Windows: `FarantAgent-<version>` (visible «Farant Agent <version>»),
    ejecutable copiado a `ProgramData\Farant\bin\farant-agent-<version>.exe`.
  - Linux: `farant-agent-<version>.service`,
    ejecutable en `/usr/local/bin/farant-agent-<version>`.
- Al instalar, el servicio antiguo sin versión (`FarantAgent` /
  `farant-agent`) se para y se borra: migración automática.
- `--uninstall` para y borra el servicio sin versión y todos los
  versionados. La configuración y el histórico local se conservan.
- Pueden coexistir dos versiones corriendo. Solo una es la **activa**
  (envía métricas, mantiene la escucha persistente y responde tasks);
  la otra espera vigilando.
- Quién manda lo decide `activo.json` en la carpeta de datos
  (`ProgramData\Farant` o `/etc/farant`): versión, pid y latido. El
  activo refresca el latido cada 5 s. Reglas:
  - Sin estado o latido caducado (>30 s): quien lo vea reclama.
  - Una versión más nueva en espera reclama tras 10 s de gracia; la
    anterior se retira a esperar y queda como **rollback**: si la
    nueva deja de latir, la anterior retoma sola.
  - Versión igual o menor que la activa: espera sin tocar nada.
- `FARANT_SIN_RELEVO=1` desactiva el mecanismo (desarrollo/pruebas).

## Paso 2 (siguiente, sin implementar)

1. El centro publica la última versión del agente (versión + URL +
   hash) y el agente activo lo comprueba en cada ciclo o por comando.
2. Descarga el ejecutable nuevo a la carpeta `bin` versionada,
   verifica el hash (y firma cuando haya certificado) y crea/arranca
   el servicio de la versión nueva.
3. La nueva reclama el puesto por el relevo del paso 1; la anterior
   queda en espera como rollback durante un periodo de gracia.
4. Si la nueva se mantiene sana (latido + conexión con el centro
   durante X minutos), se para y borra el servicio antiguo y su
   ejecutable. Si falla, la anterior retoma y se marca la versión
   como mala para no reintentar en bucle.
5. Limpieza: nunca más de dos versiones instaladas.
