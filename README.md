<div align="center">
  <img src="build/icon.png" alt="Logo do Facet Browsers Antidetect" width="120">
  <h1>Facet Browsers Antidetect</h1>
  <p>
    <strong>Vários navegadores isolados no seu computador, um para cada conta.</strong><br>
    Motor 100% nativo em Rust + Tauri v2 com Ungoogled Chromium, proxy, fingerprint e nuvem S3 opcional.
  </p>
  <p>
    <a href="#instalar"><img alt="Windows 10 e 11, x64" src="https://img.shields.io/badge/Windows-10%20%7C%2011%20x64-5B5BF7"></a>
    <a href="#instalar"><img alt="Linux x64" src="https://img.shields.io/badge/Linux-x64-5B5BF7"></a>
    <a href="package.json"><img alt="Versão 0.1.1" src="https://img.shields.io/badge/vers%C3%A3o-0.1.1-5B5BF7"></a>
    <a href="#recursos"><img alt="Português, English e Español" src="https://img.shields.io/badge/idiomas-PT%20%C2%B7%20EN%20%C2%B7%20ES-5B5BF7"></a>
    <a href="https://github.com/fcltz/Facet/stargazers"><img alt="Estrelas no GitHub" src="https://img.shields.io/github/stars/fcltz/Facet?label=estrelas&color=5B5BF7"></a>
  </p>
  <p>
    <a href="#instalar">Instalar</a> ·
    <a href="#recursos">Recursos</a> ·
    <a href="#navegadores">Navegadores</a> ·
    <a href="#privacidade">Privacidade</a> ·
    <a href="INSTALL.md">Instalação por IA</a> ·
    <a href="docs/ARCHITECTURE.md">Arquitetura</a>
  </p>
  <p><b>Português</b> · <a href="README.en.md">English</a> · <a href="README.es.md">Español</a></p>
</div>

Agências, lojas virtuais, equipes de social media e de QA precisam manter muitas contas no mesmo computador sem que uma contamine a outra. O Facet usa um motor **100% nativo em Rust + Tauri v2** (boot instantâneo, sem Electron nem Node.js no backend) para isolar cada conta com pasta própria, proxy Tokio zero-copy, fingerprint coerente com o IP e **Ungoogled Chromium** gerenciado e atualizado automaticamente — funcionando **100% local** ou, se você quiser, sincronizando perfis entre Windows e Linux via **Cloud S3 opcional**.

<p align="center">
<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/images/profiles-dark.png">
  <img alt="Tabela de perfis do Facet com grupos, tags, proxies com bandeira do país e o sistema e o navegador de cada perfil" src="docs/images/profiles-light.png" width="100%">
</picture>
<br>
<sub>Captura real do aplicativo com dados fictícios.</sub>
</p>

## Instalar

| Sistema         | Pacote                                                                                        | x64 | Situação                           |
| --------------- | --------------------------------------------------------------------------------------------- | :-: | ---------------------------------- |
| Windows 10 / 11 | Instalador NSIS (`target/release/bundle/nsis/*.exe`) e binário (`target/release/Facet.exe`)   | ✅  | Validado                           |
| Linux (x64)     | Pacotes `.deb` / `.AppImage` (`target/release/bundle/`) e binário (`target/release/Facet`)    | ✅  | Validado                           |
| macOS           | —                                                                                             |  —  | Código base multiplataforma, sem pacote |

Os pacotes publicados ficam em [Releases](https://github.com/fcltz/Facet/releases). Para compilar a partir do código, com **Rust**, **Git** e **Node.js 24** instalados:

```bash
git clone https://github.com/fcltz/Facet.git
cd Facet
npm ci          # dependências exatas do package-lock.json
npm run dist    # compila a interface, o núcleo Rust + Tauri v2 e gera os pacotes do sistema
```

Os pacotes aparecem em `target/release/bundle/nsis/` (Windows) ou `target/release/bundle/deb/` e `target/release/bundle/appimage/` (Linux). Na primeira abertura, o Facet baixa automaticamente o **Ungoogled Chromium** oficial com verificação **SHA-256** e o mantém atualizado em segundo plano.

> [!TIP]
> Vai pedir para uma IA instalar no seu PC? Entregue o **[INSTALL.md](INSTALL.md)**: ele tem o passo a passo para Windows e Linux, as verificações e os cuidados para não apagar perfis existentes.

<details>
<summary>Pré-requisitos</summary>

- **Windows 10/11 x64** ou **Linux x64**, internet na primeira preparação e cerca de **3 GB livres**.
- **Rust (`rustup` / `cargo`)** estável com `tauri-cli` v2 (`cargo install tauri-cli --version "^2"`).
- **Node.js 24.x** com npm (o `package.json` também aceita 22.13+ e 26+) e **Git**.
- No **Windows**: WebView2 Runtime (já presente no Windows 10/11) e Build Tools C++ do Visual Studio para o toolchain MSVC do Rust. Não precisa de `.NET` nem `csc.exe`.
- No **Linux** (Debian/Ubuntu): `build-essential`, `pkg-config`, `libwebkit2gtk-4.1-dev`, `libgtk-3-dev`, `libayatana-appindicator3-dev`, `librsvg2-dev`, `libxdo-dev` e `libssl-dev` (veja o comando completo em [INSTALL.md](INSTALL.md)).

</details>

<details>
<summary>Rodar sem instalar</summary>

```bash
npm run dev:desktop               # abre o app nativo em Rust/Tauri com recarga da interface
npm run pack                      # gera target/release/Facet (ou Facet.exe) sem instalador
```

- **Windows:** `.\target\release\Facet.exe`
- **Linux:** `./target/release/Facet`

</details>

<details>
<summary>O Windows avisou ao abrir o instalador</summary>

O instalador gerado localmente não tem assinatura digital, então o SmartScreen pode mostrar um aviso. Se foi você quem gerou o arquivo a partir deste repositório, use **Mais informações → Executar assim mesmo**. Não desative as proteções do Windows.

</details>

<details>
<summary>Atualizar uma instalação</summary>

```bash
git pull --ff-only
npm ci
npm run dist
```

Feche o Facet e instale a versão nova por cima. Perfis, chaves e configurações ficam em `%APPDATA%\Facet` (Windows) ou `~/.config/Facet` (Linux) e são mantidos.

</details>

## Recursos

Tudo o que um perfil precisa para parecer um computador diferente, organizado numa tabela só.

<table>
  <tr>
    <td width="50%" valign="top">
      <picture>
        <source media="(prefers-color-scheme: dark)" srcset="docs/images/fingerprint-dark.png">
        <img alt="Aba Fingerprint de um perfil Android, com o aparelho escolhido, tela, GPU, fuso e idioma" src="docs/images/fingerprint-light.png" width="100%">
      </picture>
      <br><b>Fingerprint de desktop e celular</b>
      <br>Windows, macOS e Linux, ou 9 aparelhos Android e 8 iPhones, com fuso, idioma e localização acompanhando o IP do proxy.
    </td>
    <td width="50%" valign="top">
      <picture>
        <source media="(prefers-color-scheme: dark)" srcset="docs/images/proxies-dark.png">
        <img alt="Página de proxies com status, latência, IP de saída, país, cidade e quantos perfis usam cada um" src="docs/images/proxies-light.png" width="100%">
      </picture>
      <br><b>Proxies verificados pelo próprio proxy</b>
      <br>HTTP, HTTPS e SOCKS5 com ou sem senha, importação em massa, IP, país e latência, e troca de IP nos rotativos.
    </td>
  </tr>
  <tr>
    <td width="50%" valign="top">
      <picture>
        <source media="(prefers-color-scheme: dark)" srcset="docs/images/bulk-dark.png">
        <img alt="Janela de criação em massa preparando 25 perfis de iPhone com o mesmo prefixo" src="docs/images/bulk-light.png" width="100%">
      </picture>
      <br><b>Criação em massa</b>
      <br>Até 500 perfis por vez, com sistema, grupo, tags e proxy, e um aparelho diferente para cada celular.
    </td>
    <td width="50%" valign="top">
      <picture>
        <source media="(prefers-color-scheme: dark)" srcset="docs/images/welcome-dark.png">
        <img alt="Tela de boas-vindas com a escolha entre português, inglês e espanhol" src="docs/images/welcome-light.png" width="100%">
      </picture>
      <br><b>Primeira abertura guiada</b>
      <br>Idioma, tema claro ou escuro e download automático do Ungoogled Chromium com verificação SHA-256.
    </td>
  </tr>
</table>

| Área                                | O que você ganha                                                                                                                                              |
| ----------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| **Motor nativo Rust + Tauri v2**    | Boot instantâneo, zero Electron/Node.js no backend, proxy local Tokio zero-copy, ZIP paralelo (`rayon`) e SQLite nativo (`rusqlite`).                         |
| **Perfis**                          | Pasta própria para cada perfil, vários abertos ao mesmo tempo, grupos, tags, notas, cores, busca, filtros, seleção em massa, clone e lixeira.                 |
| **Navegador exclusivo**             | **Ungoogled Chromium** baixado na primeira execução e atualizado em segundo plano com verificação SHA-256 (com opção de caminho manual).                      |
| **Proxies**                         | Forwarder local Tokio (`copy_bidirectional`) para HTTP, HTTPS (`rustls`) e SOCKS5 autenticados. Atribuir, trocar ou remover em massa.                         |
| **Proteção do IP**                  | Recusa abrir o perfil se o proxy estiver saindo pelo seu IP real. WebRTC passa só pelo proxy por padrão.                                                      |
| **Perfis em Cloud (opcional)**      | Sincronização S3-compatível (**Cloudflare R2, AWS S3, Backblaze B2, MinIO, Supabase**) com AES-256-GCM ponta-a-ponta, deduplicação e Windows ↔ Linux; 100% local quando desativada. |
| **Extensões**                       | `.zip`, `.crx`, pasta descompactada ou link da Chrome Web Store. Marque as padrão para entrarem nos perfis novos e configure-as na 1ª abertura.               |
| **Extensão Facet**                  | Bloqueio de anúncios e rastreadores com as listas do uBlock Origin, menos recursos desperdiçados e indicador de IP, velocidade e gasto do proxy.              |
| **Cookies, pacotes e backup**       | Cookies em JSON/Netscape, pacotes `FACETENC1` (`scrypt` + AES-256-GCM), backup manual ou agendado em ZIP paralelo e mudança da pasta dos perfis.              |
| **Interface**                       | Português, inglês e espanhol, tema claro ou escuro e atalhos como <kbd>Ctrl</kbd>+<kbd>N</kbd>, <kbd>Ctrl</kbd>+<kbd>Shift</kbd>+<kbd>N</kbd> e <kbd>?</kbd>. |

## Navegadores

| Navegador              | Como chega ao Facet                                                           | Extensões                        |
| ---------------------- | ----------------------------------------------------------------------------- | -------------------------------- |
| **Ungoogled Chromium** | Download e atualização automática (6h) com SHA-256; opção de caminho manual  | Carregadas na abertura do perfil |

O Facet usa exclusivamente o **Ungoogled Chromium**, garantindo compatibilidade com flags de ruído nativo, sessões isoladas e ausência de serviços do Google. O seu navegador pessoal nunca é tocado: cada perfil abre em sua própria pasta.

<details>
<summary>Limites da emulação</summary>

- O iPhone emulado roda sobre o Chromium, não sobre o Safari. Sites que testam o motor a fundo podem perceber, e as fontes do sistema seguem as disponíveis no Windows ou Linux.
- Nenhum ajuste de fingerprint garante anonimato ou uma identidade impossível de distinguir de um aparelho real.
- A atualização automática do Ungoogled Chromium pode ser desativada em **Configurações → Navegador** quando você quiser fixar uma versão específica.

</details>

## Privacidade

- **100% local por padrão:** perfis, proxies e configurações ficam no seu computador (`%APPDATA%\Facet` no Windows; `~/.config/Facet` no Linux), sem conta obrigatória nem telemetria.
- **Cloud Sync S3 opcional:** quando ativado por você, os perfis são enviados apenas para o seu próprio bucket S3-compatível (R2, AWS, B2, MinIO, Supabase), com opção de criptografia ponta-a-ponta **AES-256-GCM** antes do envio.
- **Cofre nativo do sistema:** senhas de proxy, URLs de troca de IP e chaves S3/E2E são cifradas com DPAPI no Windows e `AES-256-GCM` (`secret-tool` / chave local `0600`) no Linux.
- **Isolamento por perfil:** cada perfil guarda cookies, cache e dados dos sites numa pasta separada.
- **Proteção de rede:** checagens de IP e localização do proxy passam pelo próprio proxy, e a proteção contra vazamento compara o IP de saída com o seu IP real.
- **Fontes oficiais:** o indicador da extensão consulta a Cloudflare para IP/velocidade; o Ungoogled Chromium é baixado dos releases oficiais no GitHub com conferência SHA-256 obrigatória.
- **Cuidado ao exportar:** cookies exportados e backups dão acesso às contas; guarde-os em local privado ou use senha forte (`FACETENC1`).

## Desenvolvimento

| Comando                   | Para quê                                                                |
| ------------------------- | ----------------------------------------------------------------------- |
| `npm run dev:desktop`     | Abrir o app nativo (Rust + Tauri v2) com recarga automática da interface |
| `npm run typecheck`       | Conferir os tipos do TypeScript                                         |
| `npm run lint`            | Rodar o ESLint                                                          |
| `npm test`                | Testes unitários e de integração                                        |
| `npm run test:e2e`        | Testar a interface com Playwright e `facet-test-server`                 |
| `npm run docs:images`     | Regerar as imagens deste README com dados fictícios                     |
| `npm run build`           | Compilar frontend e binário release do Tauri                            |
| `npm run pack`            | Gerar o binário executável sem instalador                               |
| `npm run dist`            | Gerar o instalador NSIS (Windows) ou pacotes `.deb`/`.AppImage` (Linux) |
| `cargo test -p facet-core`| Executar a suíte de testes unitários e de integração em Rust            |

**Stack:** Rust · Tauri v2 · Tokio · SQLite (`rusqlite`) · React · TypeScript · Vite · Tailwind CSS · shadcn/ui · Zustand · TanStack Table · Playwright · Vitest.

A estrutura do código, os dados locais e o funcionamento interno estão em [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md).

## Contribuir

- Relate erros em [Issues](https://github.com/fcltz/Facet/issues) com a versão do Facet, o sistema operacional (Windows ou Linux) e os passos para reproduzir.
- Remova senhas, chaves S3, cookies, tokens e dados pessoais de capturas e logs antes de compartilhar.
- Rode `npm run typecheck`, `npm run lint`, `npm run test -- tests/unit` e `cargo test -p facet-core` antes de propor uma mudança.
- Mantenha os textos em português, inglês e espanhol em `src/renderer/i18n` e `resources/facet-extension/_locales`, e mantenha os três READMEs iguais.
- Agentes de IA devem seguir o [AGENTS.md](AGENTS.md).

## Licença

Ainda não há uma licença definida para o código do Facet. As listas de filtros incluídas na extensão mantêm as licenças delas (GPL-3.0, CC BY-SA 3.0 e outras), descritas em [NOTICE.txt](resources/facet-extension/NOTICE.txt).
