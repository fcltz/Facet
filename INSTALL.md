# Instalar o Facet Browsers Antidetect

Guia para pessoas e **agentes de IA** instalarem ou atualizarem o aplicativo no computador de alguém. Repositório: **https://github.com/fcltz/Facet**.

## Resumo para agentes

Execute **um comando por linha**, parando no primeiro erro.

### Windows 10/11 x64 (PowerShell)

```powershell
git --version
node --version
rustc --version
cargo --version
git clone https://github.com/fcltz/Facet.git
cd Facet
npm ci
npm run typecheck
npm run dist
Get-ChildItem .\target\release\bundle\nsis\*.exe
Get-FileHash .\target\release\bundle\nsis\*.exe -Algorithm SHA256
```

### Linux x64 (Bash)

```bash
git --version
node --version
rustc --version
cargo --version
git clone https://github.com/fcltz/Facet.git
cd Facet
npm ci
npm run typecheck
npm run dist
ls -lh target/release/bundle/deb/*.deb target/release/bundle/appimage/*.AppImage
sha256sum target/release/bundle/deb/*.deb target/release/bundle/appimage/*.AppImage
```

Depois, com a autorização do usuário, instale o pacote gerado (passo 5) e valide (passo 6).

**Pronto significa:** o instalador ou pacote existe em `target/release/bundle/` (ou o binário nativo em `target/release/`), o Facet abre pelo atalho **Facet Browsers Antidetect**, mostra as boas-vindas numa instalação nova (ou os perfis antigos numa atualização) e um perfil de teste abre e fecha com o Ungoogled Chromium.

## 1. Regras para o agente

**Faça**

- Confirme com o usuário antes de instalar, fechar o Facet ou fechar perfis abertos.
- Preserve a pasta de dados do usuário — **`%APPDATA%\Facet`** no Windows e **`~/.config/Facet`** (`$XDG_CONFIG_HOME/Facet`) no Linux — além de qualquer pasta de perfis personalizada. É lá que ficam perfis, cookies, proxies, chaves e configurações; o nome do app é **Facet Browsers Antidetect**, mas a pasta continua `Facet`.
- Use o backup do próprio Facet (Configurações → Backup) antes de atualizar quando houver dados importantes.
- Trabalhe numa pasta escolhida para o projeto e informe no fim o que foi feito, os caminhos e o que ficou pendente.

**Não faça**

- Não apague nem mova perfis, cookies, senhas, extensões, backups, chaves (`.facet.key`) ou o banco `facet.sqlite` para "resolver" um erro.
- Não feche os navegadores pessoais do usuário, não instale outros navegadores e não mexa no registro do Windows. O Facet gerencia exclusivamente o próprio **Ungoogled Chromium**.
- Não rode instaladores de terceiros para testar e não desative proteções do sistema (SmartScreen, antivírus, validação TLS).
- Não troque versões do lockfile, não rode `npm audit fix --force` e não altere o hash SHA-256 esperado do navegador para aceitar um download.
- Não grave tokens, chaves S3 ou senhas em URLs do Git, arquivos ou histórico de comandos. Se o GitHub pedir login, use o acesso normal do usuário.
- Não diga que instalou se apenas compilou o pacote.

## 2. Escolha o caminho

| Objetivo                                        | Caminho                                           |
| ----------------------------------------------- | ------------------------------------------------- |
| Há um instalador confiável em Releases          | Baixe-o, confira o hash publicado e vá ao passo 5 |
| Instalar a partir do código (o caso mais comum) | Passos 3, 4, 5 e 6                                |
| Só testar ou desenvolver, sem instalar          | Passos 3 e 4, depois `npm run dev:desktop`        |

Não presuma que existe uma release só porque o repositório existe.

## 3. Pré-requisitos

### Comuns (Windows e Linux)

- Arquitetura **x64**, com sessão gráfica.
- **Rust (`rustup`, `rustc` e `cargo`)** estável atualizado (com `tauri-cli` instalado via `cargo install tauri-cli --version "^2"` ou equivalente, necessário para `npm run pack` / `npm run dist`).
- **Node.js 24.x** com npm (o `package.json` também aceita 22.13+ e 26+).
- **Git**.
- Internet na primeira preparação e pelo menos **3 GB livres** (compilação Rust + download do Ungoogled Chromium).

### Específicos no Windows 10/11 x64

```powershell
[System.Runtime.InteropServices.RuntimeInformation]::OSArchitecture
git --version
node --version
npm --version
rustc --version
cargo --version
```

- **Microsoft Edge WebView2 Runtime** (já vem pré-instalado no Windows 10/11 atualizado).
- **Ferramentas de build C++ do Visual Studio / Windows SDK** exigidas pelo toolchain `x86_64-pc-windows-msvc` do Rust.
- Não é necessário `.NET` nem `csc.exe`, nem compilação nativa via `node-gyp` (o SQLite é compilado estaticamente em Rust via `rusqlite` `bundled`).

### Específicos no Linux x64

```bash
uname -m
git --version
node --version
npm --version
rustc --version
cargo --version
```

Instale as bibliotecas de sistema do Tauri v2 (WebKitGTK e GTK 3). Em distribuições baseadas em **Debian / Ubuntu**:

```bash
sudo apt-get update
sudo apt-get install -y \
  build-essential \
  curl \
  wget \
  file \
  pkg-config \
  libwebkit2gtk-4.1-dev \
  libgtk-3-dev \
  libayatana-appindicator3-dev \
  librsvg2-dev \
  libxdo-dev \
  libssl-dev
```

Em outras distribuições (Fedora, Arch), instale os equivalentes de `webkit2gtk4.1`, `gtk3`, `libappindicator-gtk3`, `librsvg2`, `libxdo` e `openssl` de desenvolvimento.

## 4. Baixe e prepare o código

```bash
git clone https://github.com/fcltz/Facet.git
cd Facet
npm ci
npm run typecheck
```

**Mantenha o `.npmrc`.** Ele define `ignore-scripts=true` para evitar scripts automáticos de terceiros durante `npm ci`.

O **Ungoogled Chromium** não precisa ser instalado à parte: na **primeira abertura do Facet**, caso nenhum executável seja encontrado, o aplicativo baixa automaticamente a versão mais recente do repositório oficial (`ungoogled-software/ungoogled-chromium-windows` `.zip` no Windows ou `ungoogled-software/ungoogled-chromium-portablelinux` `.tar.xz` no Linux), verifica o hash **SHA-256** oficial do release e mantém o navegador atualizado automaticamente em segundo plano a cada 6 horas (com opção de desativar em Configurações).

Se preferir pré-baixar uma cópia local para desenvolvimento ou empacotamento offline em `vendor/ungoogled-chromium`, rode:

```bash
npm run fetch-browser
```

Se a verificação SHA-256 falhar em qualquer etapa, pare e avise o usuário.

### Gerar o instalador / pacotes

```bash
npm run dist
```

Artefatos gerados:

- **Windows:** `target/release/bundle/nsis/` (`*.exe` — instalador NSIS)
- **Linux:** `target/release/bundle/deb/*.deb` e `target/release/bundle/appimage/*.AppImage`

### Compilar e rodar sem instalar

Para gerar o binário nativo sem criar instalador:

```bash
npm run pack
```

- **Windows:** `.\target\release\Facet.exe` (e recursos em `.\target\release\facet-extension\`)
- **Linux:** `./target/release/Facet` (e recursos em `./target/release/facet-extension/`)

Para rodar diretamente em modo desenvolvimento com recarga automática da interface:

```bash
npm run dev:desktop
```

Observação: o binário em `target/release/` não é portátil quanto aos dados — ele usa a pasta padrão do usuário (`%APPDATA%\Facet` no Windows ou `~/.config/Facet` no Linux), a menos que `FACET_USER_DATA_DIR` seja definida.

## 5. Instale

### Windows

Com a autorização do usuário, abra o instalador gerado pelo Explorador ou via PowerShell:

```powershell
Start-Process -FilePath (Get-ChildItem .\target\release\bundle\nsis\*.exe | Select-Object -First 1).FullName -Wait
```

O instalador NSIS é por usuário (sem administrador), deixa escolher a pasta, oferece português, inglês e espanhol, cria atalhos e inclui desinstalador. Ele não é assinado digitalmente: o SmartScreen pode avisar, e só o usuário decide seguir.

### Linux

Com a autorização do usuário:

- **Debian / Ubuntu (`.deb`):**
  ```bash
  sudo apt install ./target/release/bundle/deb/*.deb
  ```
- **Qualquer distro x64 (`.AppImage`):**
  ```bash
  chmod +x ./target/release/bundle/appimage/*.AppImage
  ./target/release/bundle/appimage/*.AppImage
  ```

## 6. Valide

1. Abra **Facet Browsers Antidetect** pelo atalho (ou pelo executável/AppImage).
2. Numa instalação nova, as boas-vindas pedem idioma (português, inglês ou espanhol) e tema, e exibem o estado do **Ungoogled Chromium**. Se ainda não estiver baixado, o Facet faz o download e a verificação SHA-256 automaticamente.
3. Crie um perfil de teste, sem contas pessoais, e abra-o. Perfis sem página própria abrem na página inicial das Configurações.
4. Feche o perfil, reinicie o Facet e confira que o perfil e as preferências continuam lá.
5. Numa atualização, confira os perfis anteriores. Se não aparecerem, verifique `%APPDATA%\Facet` (Windows) ou `~/.config/Facet` (Linux) antes de criar ou apagar qualquer coisa.

As boas-vindas não reaparecem depois de concluídas.

## 7. Atualize

Com o checkout limpo e apontando para o repositório oficial:

```bash
git status --short
git pull --ff-only
npm ci
npm run dist
```

Se houver alterações locais, preserve-as; não use `git reset --hard` nem `git clean`. Feche o Facet e instale a versão nova por cima. O identificador `app.facet.desktop`, o binário `Facet.exe` / `Facet` e a pasta de dados `Facet` (`%APPDATA%\Facet` ou `~/.config/Facet`) não mudam entre versões. Reabra os perfis para carregarem a extensão Facet atualizada.

## 8. Diagnóstico

| Sintoma                                      | O que verificar                                                                                             |
| -------------------------------------------- | ----------------------------------------------------------------------------------------------------------- |
| `git`, `node`, `npm` ou `cargo` não achados  | Instale pelos canais oficiais (`rustup.rs`, `nodejs.org`, Git) e abra outro terminal.                      |
| Erro de `tauri` ao rodar `npm run dist`      | Instale o CLI v2 do Tauri (`cargo install tauri-cli --version "^2"`) e confirme `cargo tauri --version`.   |
| Erro de `webkit2gtk` ou `gtk-3` no Linux     | Instale os pacotes `-dev` listados no passo 3 para sua distribuição.                                         |
| Erro de linker MSVC no Windows               | Instale o **Build Tools for Visual Studio** com a carga "Desenvolvimento para desktop com C++".              |
| Download bloqueado                           | Conexão, proxy corporativo e acesso ao GitHub/npm/crates.io. Não desative a validação TLS.                  |
| Ungoogled Chromium ausente ou falha SHA-256  | Confira a conexão; você pode baixar manualmente pela tela Configurações → Navegador ou `npm run fetch-browser`. |
| A segunda janela não abre                    | Já há um Facet aberto com os mesmos dados (`single-instance`): volte para ele ou feche-o normalmente.       |
| Perfis antigos não aparecem                  | Confira `%APPDATA%\Facet` (Windows) ou `~/.config/Facet` (Linux) e se `FACET_USER_DATA_DIR` está definida. |
| Proxy não conecta                            | Revise os dados do proxy no app. Nunca publique senhas, chaves S3 ou cookies num issue.                     |

Os logs ficam em `logs/` dentro da pasta de dados (`%APPDATA%\Facet\logs` no Windows ou `~/.config/Facet/logs` no Linux). Leia só o necessário e remova dados pessoais antes de compartilhar trechos.

## 9. Testes e limpeza

```bash
npm run typecheck
npm run lint
npm run test -- tests/unit
cargo test -p facet-core
```

`npm test` inclui integrações com navegador real e `npm run test:e2e` compila o frontend e `facet-test-server` para rodar o Playwright com dados isolados. `FACET_USER_DATA_DIR` isola os dados nos testes: use uma pasta criada para isso e não deixe a variável definida na sessão normal do usuário.

Depois de encerrar os testes, só **dentro do checkout** podem ser apagadas as pastas geradas `.tmp-tests`, `.tmp-e2e`, `.tmp-docs`, `test-results*` e `playwright-report`. Confira o caminho absoluto antes de apagar e nunca confunda essas pastas com `%APPDATA%\Facet`, `~/.config/Facet` ou com a pasta de perfis do usuário.
