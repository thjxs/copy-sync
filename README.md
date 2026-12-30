# copy-sync

跨平台剪贴板同步程序。Windows、KDE Plasma Wayland 和 macOS 之间可双向同步纯文本和图片，收到的图片可以直接粘贴到支持位图的应用。

## 构建

在各平台上使用稳定版 Rust 构建。macOS 还需要 Apple 命令行工具，可用 `xcode-select --install` 安装。Windows 使用 Rust 的 MSVC 工具链，需要 Visual Studio Build Tools 的「使用 C++ 的桌面开发」工作负载和 Windows SDK。

```sh
cargo build --release --locked
```

在 Linux 和 macOS 上，下文的 `copy-sync` 可替换为 `./target/release/copy-sync`。在 Windows PowerShell 中使用 `.\target\release\copy-sync.exe`。

## 首次配对

在作为监听端的设备上运行以下命令，例如 KDE。

```sh
copy-sync pair --listen
```

在另一台设备上发现并选择它。设备名重复时，使用 `discover` 显示的指纹前缀。

```sh
copy-sync discover
copy-sync pair plasma-desktop
```

两边终端都会显示本机和对方的完整公钥指纹。核对对方指纹与另一台机器显示的本机指纹一致后，在两边输入 `y`。每台设备保存一个配对对象。

## 日常同步

在两台设备的图形会话中各运行一次。

```sh
copy-sync start
```

首次接受配对的一端监听 TCP `5120`，发起配对的一端用 mDNS 查找它并自动重连。连接通过 TLS 校验双方已保存的公钥，随后开始双向同步。连接或重连后，下一次复制会触发同步。

如果网络屏蔽 mDNS，配对时可用 `copy-sync pair --addr 192.168.1.23:端口`，端口由 `pair --listen` 显示。日常运行时，在发起配对的一端用 `copy-sync start --addr 192.168.1.23:5120`。监听端如果使用了 `start --port`，请填写相应端口。

- Wayland 会话需要 `ext-data-control-v1`。可用 `wayland-info` 查看是否有 `ext_data_control_manager_v1`。
- Windows 请在登录后的桌面会话中运行。如果 Windows 防火墙提示是否允许访问，请在可信的专用网络上允许 `copy-sync.exe`，以便使用设备发现和接收入站连接。
- 两台设备都需要支持配对的版本。图片上限为 32 MiB 和 4000 万像素。

### macOS 通知

Mac 将收到的图片写入剪贴板或将文件保存到下载目录后，会自动发送系统通知。文件通知会显示保存路径。同步纯文本时不会弹出通知。

macOS 通过带有独立图标的 `copy-sync` 通知助手发送通知。首次使用时请选择「允许」。可在「系统设置 → 通知 → copy-sync」中调整横幅或提醒样式。如果只在通知中心看到记录，也请检查专注模式。

通知助手随命令行程序一起构建，首次发送通知时会自动安装到 `~/Applications/copy-sync.app`。只需分发 `copy-sync` 可执行文件。

如果权限提示超时或终端提示通知被拒绝，请在「系统设置 → 通知」中为带蓝紫色传送门图标的 `copy-sync` 开启「允许通知」。

## 从 KDE Dolphin 发送文件

构建后，用准备长期使用的 copy-sync 可执行文件安装当前用户的 Dolphin 右键菜单。

```sh
./target/release/copy-sync install-dolphin-menu
```

将两台设备更新到支持文件传输的版本，并在两边运行 `copy-sync start`。在 Dolphin 右键单击一个本地文件，选择 **Send file via copy-sync**。也可以在 Linux 终端运行 `copy-sync send-file -- <文件路径>`。

文件会通过现有的加密连接发送到已配对的设备。接收端将文件保存到系统下载目录，遇到重名时添加数字前缀。保存完成后，发送端会显示结果。
