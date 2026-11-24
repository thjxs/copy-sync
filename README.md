# copy-sync

跨平台剪贴板同步程序。KDE Plasma Wayland 和 macOS 可双向同步纯文本和图片，收到的图片可以直接粘贴到支持位图的应用。

## Usage

在一台可被两端访问的机器上启动中继。

```sh
copy-sync start --port 5120
```

在两台桌面设备的图形会话中各启动一个客户端。运行中继的机器如果也要同步剪贴板，同样需要运行客户端。

```sh
copy-sync connect --addr ws://host:5120
```

- Wayland 会话需要 `ext-data-control-v1`。可用 `wayland-info` 查看是否有 `ext_data_control_manager_v1`。
- 中继和客户端需要使用支持 `copy-sync.v2` 的版本。连接建立后，下一次复制会触发同步，图片上限为 32 MiB 和 4000 万像素。
- 命令中的 `ws://` 会把剪贴板内容以未加密的方式传给中继，请在可信网络中运行。
