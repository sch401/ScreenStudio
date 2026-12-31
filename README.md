# ScreenStudio

Windows x64 单文件录屏工具，使用 Rust、egui、WASAPI 和 FFmpeg。

支持全屏、多显示器、框选、窗口、追随鼠标、摄像头和仅音频模式。首页可实时预览当前画面和两路声音电平。默认输出目录为 Windows 文档下的 `ScreenStudio`。

框选、追随鼠标及窗口内裁剪按选区原始像素录制，不受全屏分辨率预设影响。奇数宽高使用 CPU 编码的 H.264 4:4:4，完整保留边缘。部分硬件播放器对这种格式的支持有限。

## 构建

安装 Rust 的 MSVC 工具链、Visual Studio C++ 构建工具和 Windows SDK。在仓库根目录用 PowerShell 运行以下命令。

```powershell
.\build.ps1
```

脚本从 imageio 的固定版本下载 FFmpeg 7.1，并核验 SHA256。已有匹配的 `bin\ffmpeg.exe` 时直接复用。构建结果在 `target\release\ScreenStudio.exe`。单独复制这个程序即可使用，启动时会将内置 FFmpeg 解压到临时目录。

## 自检

```powershell
cargo test --locked --release
Start-Process .\target\release\ScreenStudio.exe -ArgumentList '--self-test' -Wait
```

自检使用合成音视频，覆盖录制、暂停、恢复和导出。部分测试需要交互式 Windows 桌面。首次运行需要先执行构建脚本准备 FFmpeg。

## 代码

- [界面及录制流程](src/main.rs)
- [音频采集](src/audio.rs)
- [第三方组件说明](THIRD_PARTY.md)
