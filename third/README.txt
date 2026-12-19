Concat 本地二开 · 随仓库携带的第三方 SDK
生成日期: 2026-12-19

【原则】
third/ 只放"独立完整的纯第三方 SDK，且其中每个文件都小于 20 MB"的库，
随 git 一起提交，方便纯净 PC checkout 后少装/少下载环境。
一个 SDK 要么整套放进来，要么整套不放 —— 不放残缺的半套 SDK，
避免出现"头文件在仓库里、运行 DLL 却要另外找"的尴尬。

【内容】
third/onnxruntime/
    Microsoft.ML.OnnxRuntime 1.28.0 win-x64 CPU 版 SDK (20 个文件 / 17 MB)
    include/  完整的 16 个头文件 (onnxruntime_c_api.h / cxx_api.h 等)
    lib/      onnxruntime.dll (15.8 MB, 本目录最大文件)
              onnxruntime.lib
              onnxruntime_providers_shared.dll
              onnxruntime_providers_shared.lib
    这是该 SDK 的全部文件，编译链接和运行时都够用，无需再从 nupkg 解压。
    二进制在 .gitattributes 中标为 binary，避免 checkout 时被换行符转换破坏。

【为什么没有 FFmpeg】
FFmpeg 8.1 win64-lgpl-shared (BtbN) dev 包有 3 个 DLL 超过 20 MB：
    avcodec-62.dll   87 MB
    avfilter-11.dll  30 MB
    avformat-62.dll  22 MB
GitHub 单文件上传限制下这 3 个文件无法进仓库，且它们是运行/打包必需的，
因此按上面的原则，整个 FFmpeg SDK 都不放进 third/。
仍由 .build-env/ffmpeg-win.zip 提供：
    解压到 .build-env/ffdl/ 得到
    ffdl/ffmpeg-n8.1.3-9-g29e619e767-win64-lgpl-shared-8.1/
    需要其 include/、lib/(导入库)、bin/(7 个 DLL)。
    build_ui.bat / build_cli.bat 会检查 bin\avcodec-62.dll，缺失时给出
    明确提示并要求先解压，不会悄悄产出跑不起来的包。

【纯净 PC 上仍需安装的】
    Visual Studio BuildTools (MSVC C++ 工具集) + Windows 11 SDK 10.0.26100.0
    Rust 1.95.0 (rust-toolchain.toml 固定版本)
    LLVM 21.1.0 -> C:\llvm  (bindgen 需要 libclang.dll)
    CMake + Ninja (C:\Qt\Tools\)
    FFmpeg：解压 .build-env/ffmpeg-win.zip 到 .build-env/ffdl/
    ONNX Runtime：不需要，third/onnxruntime 已完整提供
安装顺序、下载地址、sha256、环境变量与已知坑，见 .build-env/依赖清单.txt。

【bat 的选取顺序】
    ORT_DIR / ORT_LIB_LOCATION : 优先 %ROOT%\third\onnxruntime，
                                 该路径缺失时回退 .build-env\onnxruntime-win-x64-1.28.0
    FFMPEG_DIR                 : 固定为 .build-env\ffdl\...\ffmpeg-...-8.1
两个 bat 都自带完整环境变量，不依赖用户级 PATH 配置，双击即可编译 + 打包，
最后用仅含 System32 的干净 PATH 启动 exe 验证。

【来源与校验】
ONNX Runtime: https://api.nuget.org/v3-flatcontainer/microsoft.ml.onnxruntime/1.28.0/microsoft.ml.onnxruntime.1.28.0.nupkg
              sha256 769d1d3ea8ab6cd69f737c9dd4d4462aa4ad0ccfa106eaf506efc40d7bead5db
FFmpeg:       https://github.com/BtbN/FFmpeg-Builds/releases/download/autobuild-2026-09-30-13-08/ffmpeg-n8.1.3-9-g29e619e767-win64-lgpl-shared-8.1.zip
              sha256 3e47bda1607740550141e37c0e49d1e5182b34699f15adfd137ee266d346811a
详见 scripts/ci/deps.lock 与 .build-env/依赖清单.txt。
