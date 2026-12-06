# WSL Desktop Space (`wsldesk`)

[English](README.md) | 简体中文

**WSL Desktop Space** 是一款轻量级 Windows 11 系统托盘工具。它会创建一个独立的 Windows 原生虚拟桌面，专门承载完整的 WSL 2 Linux 桌面环境（基于 WSLg 与嵌套 KDE Plasma Wayland）。

你可以直接用笔记本触控板四指滑动或 `Ctrl+Win+←/→` 在 Windows 与完整 Linux 桌面之间无感切换，获得接近双系统的流畅体验，而无需重启电脑。

## 核心特性

- **原生虚拟桌面无缝切换**：完整兼容 Windows 11 触控板四指手势、`Ctrl+Win+←/→` 以及任务视图（`Win+Tab`）。
- **真正懒加载与极低开销**：纯原生 Win32 托盘宿主，闲置 CPU 占用 `0%`，私有工作集仅约 `5–6 MB`；在你真正切入 Linux 桌面之前不会唤醒 WSL。
- **无边框全屏 KDE Plasma**：依托 WSLg 嵌套 KWin Wayland 合成器，实现 1:1 物理像素输出、HiDPI 分数缩放（如 `150%`）、D3D12 硬件图形加速、PulseAudio 音频输出与 Fcitx 5 中文输入法支持。
- **自然协调的键盘体验**：在 Linux 桌面内将 `Alt+Tab` 与 `Win`（`Super`）顺滑交给 KDE Plasma，同时保留 `Win+Tab`、`Win+Shift+S`、`Win+L`、`Ctrl+Win+←/→` 等系统快捷键；**任意状态下按 `Win+D` 都可立即回到主 Windows 桌面**，并提供 `Ctrl+Alt+Shift+Esc` 应急逃生键。
- **双向图文剪贴板**：Windows 原生剪贴板监听直连内层 Plasma Wayland 剪贴板（`ext_data_control_manager_v1`），支持 UTF-8 中英文多行文本与无损图片互传（自动修复 Windows 32 位全零 Alpha 截图变透明问题），并自动跳过密码管理器敏感内容。
- **智能桌面独占**：在 Linux 桌面上弹出的普通 Windows 窗口会自动静默弹回你上一个 Windows 桌面，同时放行跨桌固定窗口与白名单工具（如截图工具、PowerToys）。
- **异常自愈与干净回收**：兼容 Explorer 重启、系统睡眠唤醒、KWin 崩溃自动拉起与宿主异常退出恢复；退出时自动回收临时虚拟桌面与全部 Linux 会话子进程，不留残留。

## 运行要求

- **操作系统**：Windows 11 22H2 / 23H2（`10.0.22621` / `10.0.22631`，已实测 `10.0.22631.6199`）
- **WSL**：已启用 WSLg 的 WSL 2（建议运行 `wsl --update` 更新至较新版本）
- **Linux 发行版**：Ubuntu 24.04 / 26.04，已开启 `systemd=true`、具备已启用 `linger` 的非 root 桌面用户，并安装 KDE Plasma（`kwin-wayland`、`plasma-workspace`、`kscreen`、`xwayland`、`dbus-user-session`）
- **从源码构建**：Rust `1.99+`（`x86_64-pc-windows-msvc`）

## 快速上手

### 1. 构建 `wsldesk.exe`

```powershell
cargo build -p wsldesk-host --bin wsldesk --release
```

检测当前 Windows 环境与显示器信息：

```powershell
.\target\release\wsldesk.exe --detect-env | Out-Host
```

### 2. 配置 Ubuntu 桌面环境

运行交互式安装向导（每项系统修改与软件包安装都会单独弹出 `[y/N]` 确认，不会静默改动）：

```powershell
.\target\release\wsldesk.exe --wizard
```

也可以先预览安装计划（不执行任何写入）：

```powershell
wsl.exe -d Ubuntu-26.04 --exec bash linux/setup/setup_plasma_ubuntu.sh --dry-run
```

> 如果你的 WSL 发行版默认以 `root` 登录，向导会引导你选择或新建一个非 root 桌面账号（如 `wsldesk`）并开启 `linger`，无需改动你原有的 root 使用习惯。

### 3. 生成配置文件（可选）

导出默认配置到 `%APPDATA%\wsl-desktop-space\config.toml`：

```powershell
$dir = Join-Path $env:APPDATA 'wsl-desktop-space'
New-Item -ItemType Directory -Force -Path $dir | Out-Null
.\target\release\wsldesk.exe --print-default-config | Set-Content -Encoding UTF8 (Join-Path $dir 'config.toml')
```

若发行版默认用户为 `root`，在 `[wsl]` 节中指定你的非 root 桌面账号即可：

```toml
[wsl]
distro = "Ubuntu-26.04"
user = "wsldesk"
profile = "plasma_wayland"
```

### 4. 启动使用

```powershell
.\target\release\wsldesk.exe
```

程序会在系统托盘静默常驻，并自动创建名为 **Linux** 的专用虚拟桌面。此时使用四指滑动、`Ctrl+Win+→` 或 `wsldesk.exe --toggle` 切入即可启动完整 KDE Plasma 桌面。

## 快捷键说明（在 Linux 虚拟桌面上）

| 快捷键 | 效果 |
| --- | --- |
| 四指左右滑动 / `Ctrl+Win+←` / `Ctrl+Win+→` | 在 Windows 与 Linux 虚拟桌面之间切换 |
| `Win+D` | **任意状态下**立即返回主 Windows 桌面（不停止后台 Linux 会话） |
| `Alt+Tab` / `Alt+Shift+Tab` | 在 KDE Plasma 内部切换窗口 |
| `Win` / `Win+E` / `Win+方向键` | 打开 Plasma 启动器或触发 KDE `Super` 快捷键 |
| `Win+Tab` / `Win+Shift+S` / `Win+L` | 透传给 Windows（任务视图、截图工具、锁屏） |
| `Ctrl+Alt+Shift+Esc` | 应急逃生：立即解除键盘接管并返回 Windows 桌面 |

切回 Windows 桌面后，键盘钩子会立即自动卸载，完全不影响 Windows 原生快捷键（包括原生 `Win+D` 显示桌面）。

## 命令行选项

| 选项 | 说明 |
| --- | --- |
| *（无参数）* | 启动系统托盘常驻宿主 |
| `--config <路径>` | 使用指定的 TOML 配置文件启动 |
| `--toggle` | 在 Windows 桌面与 Linux 专用桌面之间切换 |
| `--start` / `--stop` / `--restart` | 启动、停止或重启 Linux 桌面会话 |
| `--wizard` | 打开交互式 Ubuntu 环境配置向导 |
| `--exit` | 停止会话、清理托管虚拟桌面并退出宿主 |
| `--detect-env` | 输出 Windows 版本、虚拟桌面适配器、显示器 DPI 与内置组件哈希 |
| `--print-default-config` | 打印默认 `config.toml` 配置内容 |
| `--check-config [路径]` | 校验配置文件格式与参数合法性 |

## 文档导航

- [快速入门与使用指南](docs/getting-started.md) — 环境准备、非 root 账号设置与日常使用说明
- [配置参考](docs/configuration.md) — `config.toml` 全部配置项详解
- [架构原理](docs/architecture.md) — Windows 宿主与 Linux 嵌套桌面的协作原理
- [常见问题与排障](docs/troubleshooting.md) — 常见环境问题处理与日志收集方式
- [更新日志](CHANGELOG.md) · [参与贡献](CONTRIBUTING.md) · [安全策略](SECURITY.md)

## 开源协议

本项目基于 [MIT License](LICENSE) 开源。
