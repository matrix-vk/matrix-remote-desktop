# Matrix Remote Desktop

可自建的临时远程协助工具。当前可构建实例专属安装包，通过管理页或公开下载页分发，并在客户端打开时自动连接绑定的实例。

## 架构

| 模块 | 当前职责 |
| --- | --- |
| `server` | Rust、Tokio 和 Axum 服务端。独立回环监听分别服务公开与管理路由，校验已签名发布清单并生成专属安装包。数据目录保存实例 UUID 和公开 HTTPS 地址。 |
| `protocol` | 两端共用的实例绑定、实例信息、协议范围和 Protobuf `Hello` / `Welcome`。 |
| `web` | TypeScript 与 Vite 分别构建管理页和公开下载页。资源内嵌进服务端，运行时仅需一个服务端进程。 |
| `desktop` | 共用连接程序 `matrix-connect` 校验证书、实例和协议，再建立 WSS 控制连接。macOS 通过 AppKit 应用打开绑定文档，Windows 与 Ubuntu 当前用终端显示连接状态。 |

完整边界与后续开发顺序见 [产品需求](docs/requirements.md) 和 [技术方案](docs/technical-design.md)。

## 本地启动

准备 Rust stable、Node.js 22.12 或更新版本和 npm。Windows 默认 Rust MSVC 工具链需要安装相应的 C++ Build Tools。

```sh
npm --prefix web ci
npm --prefix web run build
cargo build --workspace --locked
```

将 `server.example.toml` 复制为 `server.toml`，再用以下命令启动服务。

```sh
cargo run --locked -p matrix-server -- server.toml
```

- 管理页面为 `http://127.0.0.1:8081/admin/`，公开下载页面为 `http://127.0.0.1:8080/download/`。
- 管理监听上的 `/healthz` 在完整稳定发布包校验通过后返回 200。无发布包时返回 `503 packages_pending`，开发预览返回 `503 development`。
- 本机启动 A、B 两个实例时，各自使用不同配置文件、数据目录和监听端口。数据目录相对于配置文件解析，同一目录由一个进程持有。原地重启保留实例 UUID，匿名状态随进程重建。

## 导入通用资产并分发专属包

将 `public_base_url` 设置为实际 HTTPS 站点地址。以下 Caddy 示例将公开站点转发到 8080，管理页面可通过 SSH 转发访问。

```caddyfile
remote.example.org {
    reverse_proxy 127.0.0.1:8080
}
```

在 `release-assets` 目录准备以下通用资产。`Client packages and instance binding` 工作流可构建四种原生开发资产。

| 目标 | 文件名 | 稳定发布要求 |
| --- | --- | --- |
| Windows x64 | `windows-x64.exe` | 对编译出的 EXE 做 Authenticode 签名，并用 `signtool verify /pa` 验证。 |
| macOS Apple Silicon | `macos-arm64.zip` | Developer ID 签名、公证并附票的应用 ZIP。 |
| macOS Intel | `macos-x86_64.zip` | 同上，AppKit 启动器和内嵌客户端均使用 Intel 架构。 |
| Ubuntu amd64 | `ubuntu-amd64` | 在 Ubuntu 24.04 amd64 上构建，使用 `ldd` 核对运行依赖。 |

macOS 在原生系统上运行以下命令。Intel 架构相应使用 `x86_64` 和 Intel 客户端。稳定发布从发行环境设置 `MACOS_SIGNING_IDENTITY` 和 `MACOS_NOTARY_PROFILE` 后构建，签名凭证留在发行环境。

```sh
mkdir -p release-assets
bash desktop/macos/build-app.sh arm64 target/release/matrix-connect 0.1.0 target/macos-app
bash desktop/macos/archive-app.sh 'target/macos-app/Matrix Remote Desktop.app' release-assets/macos-arm64.zip
```

使用发行方 Ed25519 私钥签署清单。下面的例子签发开发预览，可只提供部分目标。稳定版将 `--channel` 设置为 `stable`，并提交四个已验证资产给签名工具。私钥文件放在发布目录和仓库之外。

```sh
python scripts/release-manifest.py release-assets --version 0.1.0 --channel development --key /secure/release-ed25519.pem
```

将命令输出的公钥填入服务端 `server.toml` 的 `[release]`。仅当实例用于开发联调时启用 `allow_development`。

```toml
[release]
bundle_dir = "release-assets"
trusted_public_key = "<发行方的 32 字节十六进制公钥>"
allow_development = true
```

启动时服务端验证发布清单签名和资产 SHA-256，并在本实例数据目录生成专属包。两套页面均提供下载，管理页可以复制公开地址。切换发行版本时修改 `bundle_dir` 并重启。旧版本专属包留在该实例数据目录，可重新指向旧的签名资产回滚。开发环境没有平台签名时，仅用预览包做联调。

### 首次打开和验收

1. **macOS 优先**。从实际 HTTPS 下载页分别下载 Apple Silicon 和 Intel 版，解压后将应用移到「应用程序」，再双击下载包里的 `Connect.mrdconnect`。在干净 macOS 上确认系统能识别签名与公证、Finder 会打开应用、实例在管理页中上线。分别打开 A、B 两个实例的文档，核对各窗口与在线状态。用签名后的实例 ZIP 解压结果执行 `codesign --verify --deep --strict` 和 `spctl --assess --type execute`。工作流还通过 LaunchServices 验证文档交付给本机 AppKit 入口。
2. **Windows**。完整解压 ZIP，从资源管理器双击 EXE。可以从不同工作目录启动同一 EXE，并核对它仍加载安装目录内的绑定。正式交付时在干净 Windows 11 检查 Authenticode 签名和实例上线。
3. **Ubuntu**。用 `apt install ./<下载的包>.deb` 安装，从应用菜单选择对应实例。安装两个实例的 DEB，确认菜单入口可以同时使用，各自上线。桌面入口目前使用终端展示状态。

GitHub 托管 runner 会启动两个本地 HTTPS 实例，通过公开下载接口生成 A、B 专属包。macOS 作业通过 LaunchServices 打开两个下载并解压的启动文档，核对在线状态先为 A 在线、B 离线，随后为双方在线。两个 macOS 作业通过后，Ubuntu 24.04 安装两个 DEB，并在虚拟显示会话中通过已安装的桌面入口验证同样的状态。成功的作业将测试专属包和 `result.json` 作为 Actions 产物上传。测试包绑定到临时 runner 实例，供验收留档。浏览器隔离属性、正式公证和 GNOME Wayland 真机冷启动仍按上述步骤检查。

### 使用连接程序单独调试

无需安装包时，可从实例的 `/api/v1/instance` 读取 `instance_id` 并手工创建调试绑定。下载包的绑定由服务端自动生成。

```json
{
  "schema_version": 1,
  "instance_id": "c2493670-7fb0-4267-84cd-a403d7fb896e",
  "display_name": "Matrix Remote Desktop",
  "public_base_url": "https://remote.example.org/"
}
```

```sh
cargo run --locked -p matrix-connect -- var/instance.json
```

连接程序保持前台运行，可在管理页查看在线状态，按 `Ctrl+C` 断开。Windows 调试可把 `instance.json` 与 `matrix-connect.exe` 放在同一目录后直接运行。开发中需要更换实例公开地址时，使用新的数据目录；保留已有绑定的地址迁移流程需要里程碑验证。

## 检查

```sh
cargo fmt --all -- --check
cargo test --workspace --locked
cargo clippy --workspace --all-targets --locked -- -D warnings
```

测试覆盖实例重启与互斥、跨实例握手拒绝、匿名状态、管理路由隔离、掉线、专属包内的绑定隔离，以及清单或资产被修改时拒绝发布。真机验收通过后进入邀请、本机授权和单屏协助。
