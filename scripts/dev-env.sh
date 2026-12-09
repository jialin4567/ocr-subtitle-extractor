# 开发环境变量（本机无 root 时的本地工具链）
# 用法：source scripts/dev-env.sh
export PATH="$HOME/.local/gtool/usr/bin:$HOME/.cargo/bin:$HOME/.local/ffmpeg:$HOME/.local/bin:$PATH"
export CPATH="$HOME/.local/gtool/usr/include:$HOME/.local/gtool/usr/include/x86_64-linux-gnu${CPATH:+:$CPATH}"
export LD_LIBRARY_PATH="$HOME/.local/gtool/usr/lib/x86_64-linux-gnu${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
export PKG_CONFIG_PATH="$HOME/.local/gtool/usr/lib/x86_64-linux-gnu/pkgconfig:$HOME/.local/gtool/usr/lib/pkgconfig:$HOME/.local/gtool/usr/share/pkgconfig${PKG_CONFIG_PATH:+:$PKG_CONFIG_PATH}"
export XDG_DATA_DIRS="$HOME/.local/gtool/usr/share:${XDG_DATA_DIRS:-/usr/local/share:/usr/share}"

# 本地测试用 FFmpeg（静态构建，不入库）；可用显式变量覆盖
export OCR_FFMPEG_PATH="${OCR_FFMPEG_PATH:-$HOME/.local/ffmpeg/ffmpeg}"
export OCR_FFPROBE_PATH="${OCR_FFPROBE_PATH:-$HOME/.local/ffmpeg/ffprobe}"
