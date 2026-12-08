#!/usr/bin/env bash
# 把带画像的示例交叉编译并部署到 Windows 靶机，附一个双击即跑的 .bat（设好 WINDUI_PROF_FILE）。
# 用法：scripts/deploy_prof.sh [user@host] [远端桌面目录] [示例名...]
# 默认：cartech@192.168.5.30、D:/UserData/Desktop/windui-demo、settings fullshowcase
#（settings 有两个对话框；fullshowcase 的控件页也有对话框）。
set -euo pipefail
HOST="${1:-cartech@192.168.5.30}"
DIR="${2:-D:/UserData/Desktop/windui-demo}"
shift 2 2>/dev/null || true
EXAMPLES=("$@"); [ ${#EXAMPLES[@]} -eq 0 ] && EXAMPLES=(settings fullshowcase)
cd "$(dirname "$0")/.."
TARGET=x86_64-pc-windows-gnu
for ex in "${EXAMPLES[@]}"; do
  cargo build --release --target $TARGET --example "$ex"
done
ssh "$HOST" "if not exist \"${DIR//\//\\}\" mkdir \"${DIR//\//\\}\"" >/dev/null
for ex in "${EXAMPLES[@]}"; do
  # 靶机上旧进程占着 exe 会覆盖失败：先尝试结束
  ssh "$HOST" "taskkill /F /IM prof_$ex.exe" >/dev/null 2>&1 || true
  scp -q "target/$TARGET/release/examples/$ex.exe" "$HOST:$DIR/prof_$ex.exe"
  # 每个示例一个 bat：D2D（默认 auto）与软件后端各一份，便于对比；日志与 exe 同目录。
  # 不设渲染器变量即 Auto（有 GPU 走 D2D）；日志每行带后端名，据此确认实际后端。
  # 示例默认 Renderer::Software（wind-setting 才是 Auto），所以 d2d 版用 WINDUI_D2D=1 强制，
  # 与 wind-setting 的真机路径对齐；soft 版作对照。日志各自成文件。
  for mode in d2d soft; do
    force=""; [ $mode = d2d ] && force='set WINDUI_D2D=1\r\n'
    printf "@echo off\\r\\ncd /d \"%%~dp0\"\\r\\nset WINDUI_FPS=1\\r\\n${force}set WINDUI_PROF_FILE=%%~dp0prof_${ex}_${mode}.log\\r\\ndel \"%%WINDUI_PROF_FILE%%\" 2>nul\\r\\nstart \"\" \"%%~dp0prof_${ex}.exe\"\\r\\n" > "/tmp/run_prof_${ex}_${mode}.bat"
    scp -q "/tmp/run_prof_${ex}_${mode}.bat" "$HOST:$DIR/run_prof_${ex}_${mode}.bat"
  done
done
echo "已部署到 $HOST:$DIR ；在靶机桌面双击 run_prof_<示例>_d2d.bat（对照 _soft.bat），操作后取 prof_<示例>_<d2d|soft>.log"
echo "取回日志： scp $HOST:$DIR/prof_settings.log ."
