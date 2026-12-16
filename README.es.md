<div align="center">
  <img src="build/icon.png" alt="Logo de Facet Browsers Antidetect" width="120">
  <h1>Facet Browsers Antidetect</h1>
  <p>
    <strong>Varios navegadores aislados en tu equipo, uno para cada cuenta.</strong><br>
    Motor 100% nativo en Rust + Tauri v2 con Ungoogled Chromium, proxy, huella y nube S3 opcional.
  </p>
  <p>
    <a href="#instalar"><img alt="Windows 10 y 11, x64" src="https://img.shields.io/badge/Windows-10%20%7C%2011%20x64-5B5BF7"></a>
    <a href="#instalar"><img alt="Linux x64" src="https://img.shields.io/badge/Linux-x64-5B5BF7"></a>
    <a href="package.json"><img alt="Versión 0.1.1" src="https://img.shields.io/badge/versi%C3%B3n-0.1.1-5B5BF7"></a>
    <a href="#funciones"><img alt="Português, English y Español" src="https://img.shields.io/badge/idiomas-PT%20%C2%B7%20EN%20%C2%B7%20ES-5B5BF7"></a>
    <a href="https://github.com/fcltz/Facet/stargazers"><img alt="Estrellas en GitHub" src="https://img.shields.io/github/stars/fcltz/Facet?label=estrellas&color=5B5BF7"></a>
  </p>
  <p>
    <a href="#instalar">Instalar</a> ·
    <a href="#funciones">Funciones</a> ·
    <a href="#navegadores">Navegadores</a> ·
    <a href="#privacidad">Privacidad</a> ·
    <a href="INSTALL.md">Instalación con IA</a> ·
    <a href="docs/ARCHITECTURE.md">Arquitectura</a>
  </p>
  <p><a href="README.md">Português</a> · <a href="README.en.md">English</a> · <b>Español</b></p>
</div>

Agencias, tiendas en línea y equipos de redes sociales y de QA necesitan mantener muchas cuentas en el mismo equipo sin que una contamine a otra. Facet usa un motor **100% nativo en Rust + Tauri v2** (arranque instantáneo, sin Electron ni Node.js en el backend) para aislar cada cuenta con su propia carpeta, un proxy Tokio zero-copy, una huella coherente con la IP y **Ungoogled Chromium** gestionado y actualizado automáticamente — funcionando **100% local** o, si lo prefieres, sincronizando perfiles entre Windows y Linux mediante **Cloud S3 opcional**.

<p align="center">
<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/images/profiles-dark.png">
  <img alt="Tabla de perfiles de Facet con grupos, etiquetas, proxies con la bandera del país y el sistema y el navegador de cada perfil" src="docs/images/profiles-light.png" width="100%">
</picture>
<br>
<sub>Captura real de la aplicación con datos ficticios. La interfaz también está en español e inglés.</sub>
</p>

## Instalar

| Sistema         | Paquete                                                                                      | x64 | Estado                               |
| --------------- | -------------------------------------------------------------------------------------------- | :-: | ------------------------------------ |
| Windows 10 / 11 | Instalador NSIS (`target/release/bundle/nsis/*.exe`) y binario (`target/release/Facet.exe`)  | ✅  | Validado                             |
| Linux (x64)     | Paquetes `.deb` / `.AppImage` (`target/release/bundle/`) y binario (`target/release/Facet`)  | ✅  | Validado                             |
| macOS           | —                                                                                            |  —  | Código base multiplataforma, sin paquete |

Los paquetes publicados están en [Releases](https://github.com/fcltz/Facet/releases). Para compilar desde el código, con **Rust**, **Git** y **Node.js 24** instalados:

```bash
git clone https://github.com/fcltz/Facet.git
cd Facet
npm ci          # dependencias exactas del package-lock.json
npm run dist    # compila la interfaz, el núcleo Rust + Tauri v2 y genera los paquetes del sistema
```

Los paquetes aparecen en `target/release/bundle/nsis/` (Windows) o `target/release/bundle/deb/` y `target/release/bundle/appimage/` (Linux). En el primer inicio, Facet descarga automáticamente el **Ungoogled Chromium** oficial con verificación **SHA-256** y lo mantiene actualizado en segundo plano.

> [!TIP]
> ¿Vas a pedirle a una IA que lo instale en tu PC? Entrégale el **[INSTALL.md](INSTALL.md)**: tiene el paso a paso para Windows y Linux, las comprobaciones y los cuidados para no borrar perfiles existentes.

<details>
<summary>Requisitos</summary>

- **Windows 10/11 x64** o **Linux x64**, conexión a internet en la primera preparación y unos **3 GB libres**.
- **Rust (`rustup` / `cargo`)** estable con `tauri-cli` v2 (`cargo install tauri-cli --version "^2"`).
- **Node.js 24.x** con npm (el `package.json` también acepta 22.13+ y 26+) y **Git**.
- En **Windows**: WebView2 Runtime (ya viene en Windows 10/11) y Build Tools C++ de Visual Studio para el toolchain MSVC de Rust. No necesita `.NET` ni `csc.exe`.
- En **Linux** (Debian/Ubuntu): `build-essential`, `pkg-config`, `libwebkit2gtk-4.1-dev`, `libgtk-3-dev`, `libayatana-appindicator3-dev`, `librsvg2-dev`, `libxdo-dev` y `libssl-dev` (consulta el comando completo en [INSTALL.md](INSTALL.md)).

</details>

<details>
<summary>Ejecutar sin instalar</summary>

```bash
npm run dev:desktop               # abre la aplicación nativa en Rust/Tauri con recarga de la interfaz
npm run pack                      # genera target/release/Facet (o Facet.exe) sin instalador
```

- **Windows:** `.\target\release\Facet.exe`
- **Linux:** `./target/release/Facet`

</details>

<details>
<summary>Windows mostró un aviso al abrir el instalador</summary>

Un instalador generado localmente no tiene firma digital, así que SmartScreen puede mostrar un aviso. Si generaste el archivo tú mismo desde este repositorio, usa **Más información → Ejecutar de todas formas**. No desactives las protecciones de Windows.

</details>

<details>
<summary>Actualizar una instalación</summary>

```bash
git pull --ff-only
npm ci
npm run dist
```

Cierra Facet e instala encima. Los perfiles, claves y la configuración están en `%APPDATA%\Facet` (Windows) o `~/.config/Facet` (Linux) y se conservan.

</details>

## Funciones

Todo lo que un perfil necesita para parecer otro equipo, organizado en una sola tabla.

<table>
  <tr>
    <td width="50%" valign="top">
      <picture>
        <source media="(prefers-color-scheme: dark)" srcset="docs/images/fingerprint-dark.png">
        <img alt="Pestaña Fingerprint de un perfil Android, con el dispositivo elegido, pantalla, GPU, zona horaria e idioma" src="docs/images/fingerprint-light.png" width="100%">
      </picture>
      <br><b>Huella de escritorio y de móvil</b>
      <br>Windows, macOS y Linux, o 9 dispositivos Android y 8 iPhone, con zona horaria, idioma y ubicación siguiendo la IP del proxy.
    </td>
    <td width="50%" valign="top">
      <picture>
        <source media="(prefers-color-scheme: dark)" srcset="docs/images/proxies-dark.png">
        <img alt="Página de proxies con estado, latencia, IP de salida, país, ciudad y cuántos perfiles usan cada uno" src="docs/images/proxies-light.png" width="100%">
      </picture>
      <br><b>Proxies verificados a través del propio proxy</b>
      <br>HTTP, HTTPS y SOCKS5 con o sin contraseña, importación masiva, IP, país y latencia, y cambio de IP en los rotativos.
    </td>
  </tr>
  <tr>
    <td width="50%" valign="top">
      <picture>
        <source media="(prefers-color-scheme: dark)" srcset="docs/images/bulk-dark.png">
        <img alt="Ventana de creación masiva preparando 25 perfiles de iPhone con el mismo prefijo" src="docs/images/bulk-light.png" width="100%">
      </picture>
      <br><b>Creación masiva</b>
      <br>Hasta 500 perfiles a la vez, con sistema, grupo, etiquetas y proxy, y un dispositivo distinto para cada móvil.
    </td>
    <td width="50%" valign="top">
      <picture>
        <source media="(prefers-color-scheme: dark)" srcset="docs/images/welcome-dark.png">
        <img alt="Pantalla de bienvenida con la elección entre portugués, inglés y español" src="docs/images/welcome-light.png" width="100%">
      </picture>
      <br><b>Primer inicio guiado</b>
      <br>Idioma, tema claro u oscuro y descarga automática de Ungoogled Chromium con verificación SHA-256.
    </td>
  </tr>
</table>

| Área                                     | Qué obtienes                                                                                                                                               |
| ---------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------- |
| **Motor nativo Rust + Tauri v2**         | Arranque instantáneo, cero Electron/Node.js en el backend, proxy local Tokio zero-copy, ZIP paralelo (`rayon`) y SQLite nativo (`rusqlite`).               |
| **Perfiles**                             | Carpeta propia para cada perfil, varios abiertos a la vez, grupos, etiquetas, notas, colores, búsqueda, filtros, selección masiva, clonado y papelera.     |
| **Navegador exclusivo**                  | **Ungoogled Chromium** descargado en la primera ejecución y actualizado en segundo plano con verificación SHA-256 (con opción de ruta manual).            |
| **Proxies**                              | Reenviador local Tokio (`copy_bidirectional`) para HTTP, HTTPS (`rustls`) y SOCKS5 autenticados. Asigna, cambia o quita en masa.                           |
| **Protección de la IP**                  | Se niega a abrir el perfil si el proxy sale por tu IP real. WebRTC pasa solo por el proxy de forma predeterminada.                                         |
| **Perfiles en Cloud (opcional)**         | Sincronización compatible con S3 (**Cloudflare R2, AWS S3, Backblaze B2, MinIO, Supabase**) con cifrado E2E AES-256-GCM, deduplicación y Windows ↔ Linux; 100% local si se desactiva. |
| **Extensiones**                          | `.zip`, `.crx`, carpeta descomprimida o enlace de la Chrome Web Store. Marca las predeterminadas para los perfiles nuevos y configúralas al iniciar.       |
| **Extensión Facet**                      | Bloqueo de anuncios y rastreadores con las listas de uBlock Origin, menos recursos desperdiciados e indicador de IP, velocidad y consumo del proxy.        |
| **Cookies, paquetes y copias**           | Cookies en JSON/Netscape, paquetes `FACETENC1` (`scrypt` + AES-256-GCM), copia manual o programada en ZIP paralelo y cambio de carpeta de los perfiles.    |
| **Interfaz**                             | Portugués, inglés y español, tema claro u oscuro y atajos como <kbd>Ctrl</kbd>+<kbd>N</kbd>, <kbd>Ctrl</kbd>+<kbd>Shift</kbd>+<kbd>N</kbd> y <kbd>?</kbd>. |

## Navegadores

| Navegador              | Cómo llega a Facet                                                                   | Extensiones                  |
| ---------------------- | ------------------------------------------------------------------------------------ | ---------------------------- |
| **Ungoogled Chromium** | Descarga y actualización automática (6h) con SHA-256; opción de ruta manual         | Se cargan al abrir el perfil |

Facet utiliza exclusivamente **Ungoogled Chromium**, lo que garantiza compatibilidad con flags nativas de ruido, sesiones aisladas y ausencia de servicios en segundo plano de Google. Tu navegador personal nunca se toca: cada perfil se abre en su propia carpeta.

<details>
<summary>Límites de la emulación</summary>

- El iPhone emulado funciona sobre Chromium, no sobre Safari. Los sitios que analizan el motor a fondo pueden notarlo, y las fuentes del sistema siguen siendo las de Windows o Linux.
- Ningún ajuste de huella garantiza el anonimato ni una identidad imposible de distinguir de un dispositivo real.
- La actualización automática de Ungoogled Chromium puede desactivarse en **Configuración → Navegador** si prefieres fijar una versión concreta.

</details>

## Privacidad

- **100% local por defecto:** perfiles, proxies y configuración se quedan en tu equipo (`%APPDATA%\Facet` en Windows; `~/.config/Facet` en Linux), sin cuenta obligatoria ni telemetría.
- **Cloud Sync S3 opcional:** cuando lo activas, los perfiles se envían únicamente a tu propio bucket compatible con S3 (R2, AWS, B2, MinIO, Supabase), con cifrado opcional de extremo a extremo **AES-256-GCM** antes de subir.
- **Almacén nativo del sistema:** contraseñas de proxy, URL de cambio de IP y claves S3/E2E se cifran con DPAPI en Windows y `AES-256-GCM` (`secret-tool` / clave local `0600`) en Linux.
- **Aislamiento por perfil:** cada perfil guarda cookies, caché y datos de los sitios en una carpeta separada.
- **Protección de red:** las comprobaciones de IP y ubicación de un proxy pasan por el propio proxy, y la protección contra fugas compara la IP de salida con tu IP real.
- **Fuentes oficiales:** el indicador de la extensión consulta a Cloudflare para IP y velocidad; Ungoogled Chromium se descarga de los releases oficiales en GitHub con verificación SHA-256 obligatoria.
- **Cuida tus exportaciones:** las cookies exportadas y las copias de seguridad dan acceso a las cuentas; guárdalas en un lugar privado o protégelas con contraseña (`FACETENC1`).

## Desarrollo

| Comando                    | Para qué                                                                  |
| -------------------------- | ------------------------------------------------------------------------- |
| `npm run dev:desktop`      | Abrir la aplicación nativa (Rust + Tauri v2) con recarga de la interfaz   |
| `npm run typecheck`        | Comprobar los tipos de TypeScript                                         |
| `npm run lint`             | Ejecutar ESLint                                                           |
| `npm test`                 | Pruebas unitarias y de integración                                        |
| `npm run test:e2e`         | Probar la interfaz con Playwright y `facet-test-server`                   |
| `npm run docs:images`      | Regenerar las imágenes de este README con datos ficticios                 |
| `npm run build`            | Compilar frontend y binario release de Tauri                              |
| `npm run pack`             | Generar el binario ejecutable sin instalador                              |
| `npm run dist`             | Generar el instalador NSIS (Windows) o paquetes `.deb`/`.AppImage` (Linux) |
| `cargo test -p facet-core` | Ejecutar la suite de pruebas unitarias y de integración en Rust           |

**Stack:** Rust · Tauri v2 · Tokio · SQLite (`rusqlite`) · React · TypeScript · Vite · Tailwind CSS · shadcn/ui · Zustand · TanStack Table · Playwright · Vitest.

La estructura del código, los datos locales y el funcionamiento interno están en [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) (en portugués).

## Contribuir

- Reporta errores en [Issues](https://github.com/fcltz/Facet/issues) con la versión de Facet, el sistema operativo (Windows o Linux) y los pasos para reproducirlo.
- Quita contraseñas, claves S3, cookies, tokens y datos personales de capturas y registros antes de compartirlos.
- Ejecuta `npm run typecheck`, `npm run lint`, `npm run test -- tests/unit` y `cargo test -p facet-core` antes de proponer un cambio.
- Mantén los textos en portugués, inglés y español en `src/renderer/i18n` y `resources/facet-extension/_locales`, y mantén iguales los tres README.
- Los agentes de IA deben seguir el [AGENTS.md](AGENTS.md).

## Licencia

Todavía no se ha definido una licencia para el código de Facet. Las listas de filtros incluidas en la extensión conservan sus licencias (GPL-3.0, CC BY-SA 3.0 y otras), descritas en [NOTICE.txt](resources/facet-extension/NOTICE.txt).
