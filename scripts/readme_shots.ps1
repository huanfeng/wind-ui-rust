# 生成 README / README.en 用的界面配图，输出到 docs/images/。
#
# 用法：powershell scripts/readme_shots.ps1
#
# 与 screenshots.ps1 的分工：那个是**回归比对**用的（phase0–5 全量截屏，比对像素差异），
# 这个是**文档配图**用的（只截 README 摆出来的那几张，尺寸与点击状态都调过）。
#
# 交互一律用 --click-on <文字>（按界面上画着的字找控件），不写坐标：坐标依赖示例当前的
# 布局，改了窗口尺寸、侧栏宽度或标题栏高度就会打偏，而且打偏是无声的——截出来跟没点
# 一样（「标点表格」那张就这样失效过：按钮挪了 2 像素）。找不到字时会打印界面上现有的字。
# 生成后仍请**逐张看一眼**。想知道界面上有哪些字、在哪，加 --dump-tree。
$ErrorActionPreference = "Stop"
$out = "docs/images"
New-Item -ItemType Directory -Force -Path $out | Out-Null

function Shot($name, $file, $extra) {
    Write-Host "==> $file"
    $png = Join-Path $out "$file.png"
    & cargo run --quiet --release --example $name -- --screenshot $png @extra
    if ($LASTEXITCODE -ne 0) { throw "示例 $name 截屏失败" }
}

# hero：设置窗的「输入」页 —— 一屏里 segmented / stepper / dropdown / slider / switch / chip 都在。
# 点左侧栏的「输入」。
Shot "settings"     "settings-input"  @("--click-on", "输入")

# 设置窗的模态对话框：点右上角「标点表格」按钮。
Shot "settings"     "settings-dialog" @("--click-on", "标点表格")

# 控件总览：默认停在「表单」页。
Shot "fullshowcase" "fullshowcase"    @()

# 主题：点顶部「海洋」按钮，截 TOML 自定义主题生效后的样子。
Shot "theming"      "theming"         @("--click-on", "海洋")

# 其余三张都是打开即所见，无需交互。
Shot "virtual_list" "virtual-list"    @()
Shot "image"        "image"           @()
Shot "about"        "about"           @()

Write-Host "`nREADME 配图已生成于 $out/"
Get-ChildItem $out -Filter *.png | Select-Object Name, @{N = "KB"; E = { [math]::Round($_.Length / 1KB, 1) } }
