# 开发环境变量（本机无 root 时的本地工具链）
# 用法：source scripts/dev-env.sh
export PATH="$HOME/.local/gtool/usr/bin:$HOME/.cargo/bin:$PATH"
export CPATH="$HOME/.local/gtool/usr/include:$HOME/.local/gtool/usr/include/x86_64-linux-gnu${CPATH:+:$CPATH}"
export LD_LIBRARY_PATH="$HOME/.local/gtool/usr/lib/x86_64-linux-gnu${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
