# templates/

设计阶段 S0 资产（Hatch Builder 规范 v5.1 §1、§4）。

## lightweight-brief.html

轻量模板：design token 子集 + 基础组件（hero、标签、关键结论、卡片、
对照表、引用、提示、局限、参考文献）。主循环在 S0 档套用它生成初稿；
实验 1 的 A 初稿也用它生成。

使用规则（规范 §4 成品规则）：

- 自包含单文件：CSS 内联，无 CDN、无外链、无 JS。
- 正文只写在 sanitizer 白名单内的静态元素里（p、h1–h6、li、table、
  blockquote 等）；不用 JS 生成正文，不把正文放进 button、select、svg
  等会被整块丢弃的元素。
- 填冻结正文时按 `<!-- SLOT: … -->` 的位置填，不要改 token 名。
- 阅读版（原生 artifact）会剥掉 `<style>` 与 class，只留文字与结构——
  排版是加分项，正文完整才是必过项（规范 §3.2 正文核对）。
