# Arquitetura do Facet Browsers Antidetect

## Processos e fronteiras

O Facet usa uma arquitetura **100% nativa em Rust (`crates/facet-core` + `src-tauri` com Tauri v2)** acoplada a uma interface em **React, TypeScript e Vite (`src/renderer` + `src/shared`)**. Não há Electron nem Node.js embutidos no runtime do aplicativo.

| Área                        | Responsabilidade                                                                                  |
| --------------------------- | ------------------------------------------------------------------------------------------------- |
| `crates/facet-core`         | Núcleo Rust: SQLite (`rusqlite`), segredos, proxies Tokio, navegador, CDP, ZIP, backup e Cloud S3 |
| `src-tauri`                 | Shell Tauri v2 (`Facet`), janela `"main"`, instância única, diálogos nativos (`rfd`) e ponte IPC  |
| `src/renderer`              | Interface React 19, traduções (`pt-BR`, `en`, `es`), formulários, tabela virtualizada e Zustand   |
| `src/shared`                | Schemas Zod, tipos, contratos IPC, constantes e dados compartilhados de fingerprint               |
| `drizzle`                   | Migrations SQL (`0000`..`0011`) embutidas no binário e aplicadas antes de abrir a janela          |
| `resources/facet-extension` | Extensão integrada (bloqueio de conteúdo e indicador de proxy) e avisos de terceiros              |
| `scripts`                   | Geração de ícones, listas de bloqueio e download auxiliar do Ungoogled Chromium em dev            |
| `tests`                     | Testes unitários, integração, cenários E2E (Playwright + `facet-test-server`) e capturas do README |

### Ponte IPC segura (Tauri v2)

- Em [tauri.conf.json](../src-tauri/tauri.conf.json), `app.withGlobalTauri` é `false`, evitando expor APIs globais do Tauri no contexto web.
- A capability em [default.json](../src-tauri/capabilities/default.json) restringe as permissões padrão e de eventos exclusivamente à janela `"main"`.
- O script [bridge.js](../src-tauri/src/bridge.js) é injetado na inicialização da webview e expõe `window.api` via `Object.freeze(...)` (`writable: false`, `configurable: false`), contendo apenas `invoke`, `on`, `platform`, `initialLanguage` e `initialWelcome`.
- Tanto `invoke` quanto `on` aplicam allowlists estritas de canais (`INVOKE_CHANNELS` e `EVENT_CHANNELS`) antes de acionar `window.__TAURI_INTERNALS__`.
- No backend ([main.rs](../src-tauri/src/main.rs)), o único comando Tauri exposto (`facet_invoke`) rejeita chamadas de qualquer janela cujo rótulo seja diferente de `"main"` e delega o despacho tipado para `FacetContainer::dispatch_invoke` (`crates/facet-core/src/rpc.rs`), retornando envelopes padronizados `{ ok, data | error }`. Eventos do backend são emitidos somente para a janela `"main"` pelo canal `"facet://event"`.

## Dados locais e SQLite

As raízes de dados padrão por plataforma são resolvidas em [paths.rs](../crates/facet-core/src/paths.rs), preservando a pasta `Facet` entre atualizações:

- **Windows:** `%APPDATA%\Facet` (com fallback para `%USERPROFILE%\AppData\Roaming\Facet`)
- **Linux:** `$XDG_CONFIG_HOME/Facet` ou `~/.config/Facet`
- **Sobrescrita isolada:** `FACET_USER_DATA_DIR` substitui a raiz em ambientes de teste e automação.

```text
Facet/
├── data/
│   ├── facet.sqlite        # perfis, proxies, grupos, tags, extensões, cloud e configurações
│   └── .facet.key          # chave local 0600 no Linux (fallback quando secret-tool não está disponível)
├── browsers/
│   └── ungoogled-chromium/ # versões gerenciadas + current.json + facet-browser.json
├── profiles/<id>/          # dados de navegação de cada perfil
├── extensions/             # biblioteca de extensões por versão
├── identity/               # recursos de identificação dos perfis
├── backups/                # destino padrão dos backups
├── logs/                   # logs locais
└── tmp/                    # staging de pacotes e restaurações
```

A raiz dos perfis pode ser movida pelo app. Movimentação (`relocate.rs`) e restauração (`backup.rs` com `.pending-restore.json`) gravam marcadores atômicos para retomar ou aplicar alterações após reinicialização. Não mova bancos ou diretórios manualmente enquanto o aplicativo estiver aberto.

- **SQLite nativo:** [db/mod.rs](../crates/facet-core/src/db/mod.rs) usa `rusqlite` com a feature `bundled` (sem dependência externa de biblioteca SQLite no sistema), `PRAGMA journal_mode = WAL`, `PRAGMA foreign_keys = ON`, `PRAGMA synchronous = NORMAL`, `PRAGMA mmap_size = 67108864` e `busy_timeout` de 5000 ms.
- **Migrations:** As migrations SQL em `drizzle/` (`0000_initial` até `0011_ungoogled_only_and_cloud`) são compiladas no binário via `include_str!` e aplicadas transacionalmente em [migrations.rs](../crates/facet-core/src/db/migrations.rs) com verificação final de integridade (`PRAGMA foreign_key_check`). Configurações legadas em `data/settings.json` são importadas uma única vez.
- **Cofre de segredos ([secrets.rs](../crates/facet-core/src/secrets.rs)):**
  - No **Windows**, senhas de proxy, URLs de rotação de IP, tokens e credenciais S3/E2E usam DPAPI nativo (`CryptProtectData` / `CryptUnprotectData` via `windows-sys`).
  - No **Linux**, usam `AES-256-GCM` com cabeçalho versionado `FCT1` e chave mestra de 256 bits armazenada via Secret Service (`secret-tool`) ou no arquivo `data/.facet.key` com permissão `0600`.
  - Em testes determinísticos, `FACET_TEST_SECRETS=1` ativa `TestSecretBox`.

## Navegador exclusivo: Ungoogled Chromium

O Facet oferece suporte **exclusivo ao Ungoogled Chromium** (reforçado no schema pela constraint `profiles_browser_check` na migration `0011`).

### Resolução, download e atualização automática

Em [updater.rs](../crates/facet-core/src/browser/updater.rs), o executável é resolvido na seguinte ordem:

1. `FACET_TEST_BUNDLED_BROWSER` (apenas para testes, ou `"none"` para pular binário embutido).
2. Caminho manual definido em Configurações (`browser_paths.ungoogled`).
3. Versão gerenciada em `browsers/ungoogled-chromium/current.json` apontando para `<versão>/chrome(.exe)`.
4. Binário pré-empacotado em `<resources>/browsers/ungoogled-chromium/` ou `vendor/ungoogled-chromium/`.

Se o navegador ainda não estiver presente na primeira execução (`BrowserUpdater::ensure_installed`), o Facet consulta a release mais recente do GitHub e baixa automaticamente o pacote oficial da plataforma:

- **Windows:** `ungoogled-software/ungoogled-chromium-windows` (`*_windows_x64.zip` / `arm64`)
- **Linux:** `ungoogled-software/ungoogled-chromium-portablelinux` (`*-x86_64_linux.tar.xz` / `arm64`)

Todo download exige e valida o digest **SHA-256** oficial do asset antes da extração em diretório temporário de staging (com proteção contra path traversal e rejeição de symlinks/hardlinks), grava `facet-browser.json` e atualiza `current.json` atomicamente. Em segundo plano, o loop de atualização (`spawn_auto_update_loop`) verifica novas versões na inicialização e a cada **6 horas** (podendo ser desativado em Configurações via `browserAutoUpdate`). Versões antigas só são removidas pelo `collect_garbage` depois que nenhuma sessão ativa as referencia.

### Cache de capacidades e abertura de perfis

- **Cache persistente de capacidades:** `probe_browser_info` ([fingerprint.rs](../crates/facet-core/src/browser/fingerprint.rs)) consulta a tabela `browser_capabilities_cache` no SQLite indexada por `executable_path`, `file_size` e `mtime_ms`. Em cache hit, o boot evita spawn `--headless=new` repetido (< 0,5 ms).
- **Fluxo de abertura ([launcher.rs](../crates/facet-core/src/browser/launcher.rs)):**
  1. Com proxy atribuído, executa uma checagem prévia pelo proxy local do perfil (IP de saída, comparação com IP real e geolocalização com reuso de cache quando o IP coincide).
  2. Inicia o Ungoogled Chromium em `about:blank` com porta CDP efêmera (`--remote-debugging-port=0`), `--disable-blink-features=AutomationControlled`, `--test-type`, `--restore-last-session` (após limpar a sessão nativa anterior para manter cookies de sessão sem reabrir abas antigas), `profile.cookie_controls_mode = 2` e flags nativas de ruído quando habilitadas (`--fingerprinting-canvas-image-data-noise`, `--fingerprinting-canvas-measuretext-noise`, `--fingerprinting-client-rects-noise`).
  3. Aplica o fingerprint via CDP nessa aba antes de navegar para a primeira URL (impedindo vazamento de User-Agent e Client Hints originais na primeira requisição); URLs adicionais abrem em novas abas.
  4. Marca o perfil como aberto assim que a navegação inicial é disparada.

### Processos O(1) e barra de tarefas nativa

- **Detecção de processos ([process.rs](../crates/facet-core/src/browser/process.rs)):**
  - **Linux:** caminho rápido O(1) lendo o symlink `SingletonLock` (`<hostname>-<pid>`) e inspecionando `/proc/<pid>/{cmdline,stat,exe}`, com fallback de varredura em `/proc` quando necessário.
  - **Windows:** caminho rápido O(1) abrindo `lockfile` com `CreateFileW` (`FILE_SHARE_NONE`) para detectar uso exclusivo, combinado com chamadas Win32 diretas via `windows-sys` (`OpenProcess`, `NtQueryInformationProcess`, `QueryFullProcessImageNameW`, `GetProcessTimes`, `CreateToolhelp32Snapshot`).
- **Identidade de janela ([taskbar.rs](../crates/facet-core/src/browser/taskbar.rs)):**
  - **Windows:** executa in-process em uma thread dedicada **STA COM** (`CoInitializeEx(COINIT_APARTMENTTHREADED)`) com `SetWinEventHook` (`EVENT_OBJECT_CREATE` / `EVENT_OBJECT_SHOW`), `SHGetPropertyStoreForWindow` / `IPropertyStore` (`AppUserModel.ID`, `RelaunchCommand`, `RelaunchIconResource`, `RelaunchDisplayNameResource`) e `WM_SETICON` — sem PowerShell e sem executável helper C# externo.
  - **Linux:** define `--class=facet-profile-<serial>` no lançamento do processo.

## Proxies Tokio assíncronos e proteção contra vazamento

O Chromium não recebe usuário e senha na flag `--proxy-server`. Em [forwarder.rs](../crates/facet-core/src/proxy/forwarder.rs), cada perfil com proxy recebe um forwarder local em `127.0.0.1` sobre Tokio:

- **Encaminhamento zero-copy:** túneis TCP usam `tokio::io::copy_bidirectional` com contabilização lock-free via `AtomicU64` (`upload` e `download`), sem alocação por pacote.
- **Protocolos suportados:** HTTP, HTTPS (TLS com `rustls` + `webpki-roots`) e SOCKS5 (RFC 1928/1929 com handshake e autenticação em `socks5.rs`).
- **Endpoint stealth de consumo:** requisições internas para `http://usage.facet.test/` autenticadas pelo cabeçalho `x-facet-usage` com o ID da extensão integrada são respondidas localmente pelo forwarder sem trafegar pelo proxy remoto.
- **Verificação paralela e anti-vazamento ([checker.rs](../crates/facet-core/src/proxy/checker.rs)):** `ProxyChecker` coordena até `MAX_PARALLEL_CHECKS = 8` checagens simultâneas via `CheckLimiter` (`tokio::sync::Semaphore`) com `CancelToken`. Todas as sondagens de saída e Geo-IP passam pelo próprio proxy local e são comparadas ao `RealIpProbe`; se o IP de saída coincidir com o IP real da máquina, o lançamento é bloqueado (`ProxyRealIp`). Credenciais e URLs de troca de IP são redigidas antes de gravar logs ou retornar erros.

## Extensão Facet e Fingerprint

- **Extensão integrada (`resources/facet-extension`):** mantém ID estável (`afidfmghojomlblkphfndjnaipnmcglb`) e é instalada/atualizada mantendo as preferências do usuário. As listas de bloqueio vêm dos recursos incluídos ([NOTICE.txt](../resources/facet-extension/NOTICE.txt)). O popup e o indicador oferecem `pt-BR`, `en` e `es`, consultando a Cloudflare para exibir IP/latência/velocidade e `usage.facet.test` para exibir consumo do proxy local.
- **Fingerprint:** os modos Nativo e Emulação combinam as capacidades observadas do Ungoogled Chromium com overrides via CDP (tela, hardware, fuso, idioma, geolocalização, WebRTC e ruído). A emulação não substitui o motor Chromium pelo Safari nem instala fontes de outro sistema operacional; nenhuma configuração garante indetectabilidade absoluta.

## Arquivos paralelos, criptografia e Cloud Sync S3

### ZIP paralelo e transferência cifrada (`FACETENC1`)

- **ZIP paralelo ([zip_parallel.rs](../crates/facet-core/src/archive/zip_parallel.rs)):** comprime lotes de arquivos em paralelo usando `rayon` (`par_iter`) com `flate2` e verifica limites (`ZipLimits`) e caminhos relativos na extração.
- **Criptografia `FACETENC1` ([crypto.rs](../crates/facet-core/src/archive/crypto.rs)):** pacotes protegidos por senha derivam chave de 256 bits via `scrypt` (`N=131072, r=8, p=1`), validam senha com HMAC-SHA256 (`facet-transfer-verifier-v1`) e cifram fluxos em registros de até 1 MiB com `AES-256-GCM` e nonce sequencial vinculado ao índice e marcador de fim de fluxo.

### Cloud Sync S3 opcional (`crates/facet-core/src/cloud/`)

O recurso de **Cloud Sync é opcional e vem desativado por padrão**; quando desligado, o Facet opera 100% localmente sem qualquer comunicação em nuvem.

- **Cliente S3 pure-Rust ([s3_client.rs](../crates/facet-core/src/cloud/s3_client.rs)):** implementa assinatura **AWS Signature V4** sobre `reqwest` + `rustls` com URLs path-style compatíveis com **Cloudflare R2, AWS S3, Backblaze B2, MinIO e Supabase Storage**.
- **Criptografia ponta-a-ponta e deduplicação ([sync_service.rs](../crates/facet-core/src/cloud/sync_service.rs)):**
  - Antes do upload, cada perfil é empacotado com deduplicação por `content_sha256` (comparado contra a tabela local `cloud_profiles` e o `manifest.json` remoto, pulando perfis sem alterações).
  - Quando a criptografia E2E está habilitada, o pacote ZIP é selado localmente com cabeçalho `FCLD` + `scrypt` + `FACETENC1` (`AES-256-GCM`) antes de ser enviado ao bucket.
- **Portabilidade Windows ↔ Linux ([profile_data.rs](../crates/facet-core/src/archive/profile_data.rs)):** em modo portável/cloud, caches voláteis do Chromium, locks/logs e bancos vinculados à criptografia local do sistema operacional (`Network/Cookies`, `Login Data`, `Login Data For Account`) são excluídos e o campo `os_crypt` é removido de `Local State`. Cookies e metadados trafegam de forma portável no pacote e são reaplicados via CDP na próxima abertura.

## Builds e verificação

- `npm ci` instala as dependências exatas do `package-lock.json` respeitando `.npmrc` (`ignore-scripts=true`).
- `npm run typecheck` valida os projetos TypeScript (`tsconfig.node.json` e `tsconfig.web.json`).
- `npm run lint` executa o ESLint.
- `npm test` executa Vitest (`tests/unit` e integrações); `npm run test -- tests/unit` roda apenas os testes unitários rápidos.
- `npm run test:e2e` compila os ícones, o frontend Vite e o binário auxiliar `facet-test-server` (`crates/facet-core`) e executa a suíte Playwright.
- `npm run docs:images` regenera as capturas de `docs/images/` (temas claro e escuro) com dados sintéticos em `.tmp-docs` via `playwright.docs.config.ts`.
- `npm run build` compila frontend e o binário release Tauri (`target/release/Facet` ou `Facet.exe`).
- `npm run pack` gera o binário empacotável sem instalador (`cargo tauri build --no-bundle`).
- `npm run dist` gera os instaladores e pacotes finais (`target/release/bundle/nsis/*.exe` no Windows; `target/release/bundle/deb/*.deb` e `target/release/bundle/appimage/*.AppImage` no Linux).
- `cargo check -p facet-core --target x86_64-pc-windows-gnu` verifica a compilação cruzada do núcleo Windows a partir do Linux.

`node_modules`, `vendor`, `out`, `target`, `src-tauri/gen`, resultados de testes e `_metadata` gerado pelo Chromium ao carregar a extensão descompactada são artefatos locais e não vão para o Git.
