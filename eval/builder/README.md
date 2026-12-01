# HTML 设计同题小试

给对照组和实验组各准备一个独立的 Hatch home、工作区和会话。用同一版本的 Hatch、同一模型和预算，以及同一份正文和交付要求。

- 对照组按现有流程生成 HTML。
- 实验组把 `skills/html-design/SKILL.md` 装到该 home 的 `skills/html-design/SKILL.md`，并在其 `config.toml` 中设置：

```toml
[skills]
load = ["html-design"]
```

分别用 `hatch --home <对应目录> chat` 跑同一道题。实验组先定设计方案，再写 HTML。核对两份正文后，在同一浏览器和宽度下匿名比较信息层级、排版可读性和整体观感，记录调用数和 token。

`brief-style-example.css` 供复现早期调研简报样式。首轮同题小试按各组流程生成实际页面。
