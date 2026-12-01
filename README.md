<p align="center">
  <img src="docs/images/icon.png" width="64" alt="WordSide · 词伴图标">
</p>
<h1 align="center">WordSide · 词伴</h1>
<p align="center">选中或指着一个词，看一眼释义，接着读。<br>极简的 Windows 划词词典。</p>
<p align="center"><strong>Windows x64 · Cambridge Dictionary</strong></p>
<p align="center">
  <a href="https://github.com/caoshuo2003/wordside/releases/latest">下载</a> ·
  <a href="docs/USER-GUIDE.md">使用指南</a> ·
  <a href="docs/FAQ.md">常见问题</a> ·
  <a href="docs/PRIVACY.md">隐私与数据</a>
</p>

<p align="center">
  <img src="docs/images/demo.gif" width="720" alt="选中 record，半透明的玻璃卡片在单词下方出现，透出背后的插图；鼠标依次滑过三条释义，每条都浮起一层玻璃高亮">
</p>

WordSide 只做一件事：**查词**。在任何应用里选中一个英文单词或短语，原词下面就出现一张小卡片，上面是 Cambridge Dictionary 的中文释义、英文解释、音标和发音。选不了字的图片、扫描件、视频画面，按快捷键后用鼠标指着词也能查。看完点别处，卡片就收起，焦点一直留在你正在读的地方。

没有主窗口，没有生词本，不记查询记录，也不做整句翻译。它平时只在托盘里待命，是一个约 2 MB 的原生小程序。

## 开始使用

从[发布页](https://github.com/caoshuo2003/wordside/releases/latest)下载安装版（推荐）或单个 exe，需要 Windows x64 和能访问 Cambridge 的网络。安装版只装给当前用户，不需要管理员权限。程序没有数字签名，Windows 可能提示“已保护你的电脑”，点“更多信息”→“仍要运行”。

| 怎么查 | 操作 |
|---|---|
| 选中就查 | 双击或拖选英文单词；在设置页关掉“自动划词”后，先在词尾出一个小圆点，停上去或点一下才查 |
| 快捷键 | 选中单词后按 **Ctrl+Alt+A**；左键点托盘图标打开设置页修改 |
| 指着查 | 没选中文字时按快捷键，指针变成工字加小圈，指着英文单词停一下就高亮，点一下出卡片 |
| 直接打字 | 卡片开着或指着查时直接输入单词，按 Enter |

## 卡片上有什么

<table>
  <tr>
    <td><img src="docs/images/preview-light.png" alt="浅色：选中 record 后弹出的卡片"></td>
    <td><img src="docs/images/preview-dark.png" alt="深色：同一张卡片"></td>
  </tr>
  <tr>
    <td align="center">浅色</td>
    <td align="center">深色</td>
  </tr>
</table>

*0.3.1 的截图，词条为示例数据；0.4.0 的卡片更简洁，读音跟在单词后面。[图片说明](docs/SCREENSHOTS.md)*

- **释义**：中文在前，英文解释在后；按词性分组，例句点开才显示；固定短语显示短语本身。
- **发音**：英式、美式音标跟在单词后面，点一下直接播放。
- **选词不用太准**：多选到的标点、符号、旁边的中文、脚注编号会自动去掉；查不到时给出拼写建议。
- **键盘就够用**：↓ 选择释义，→ 展开例句，Tab 切换词性，Esc 收起。
- **不打扰**：出在原词那一行下面，不盖住原词，不抢原窗口的焦点；点外面、在外面滚一下或回原窗口打字就收起。
- **跟着背景**：深色页面上是深色卡片，浅色页面上是浅色；柔和的半透明玻璃，鲜艳的背景透出一点彩光。也可以固定浅色或深色。
- **大小随你**：Ctrl+滚轮或拖边缘，80%–140% 等比缩放，会记住。

读不到选区的地方，用指着查或直接打字。更多用法见[使用指南](docs/USER-GUIDE.md)，取词限制和网络问题见[常见问题](docs/FAQ.md)。

## 隐私

查询的单词会发送给 Cambridge 来取得词条；设置保存在本机，词条只在内存里短暂缓存，退出即清空，不保存任何查询记录。详见[隐私与本地数据](docs/PRIVACY.md)。

## 致谢

**Cambridge 解析实现基于 [Nongfsq/cambridge-dictionary-api](https://github.com/Nongfsq/cambridge-dictionary-api) 修改与移植。** 该项目继承自 [chenelias/cambridge-dictionary-api](https://github.com/chenelias/cambridge-dictionary-api)，保留原作者 **EliasChen** 的署名与 MIT 许可。

词典内容来自 [Cambridge Dictionary](https://dictionary.cambridge.org/)。WordSide 是独立项目，与 Cambridge 没有官方关联。自有代码的开源许可尚未选定，第三方组件遵循各自许可，详见[项目来源](docs/ATTRIBUTION.md)与[许可声明](NOTICE.md)。

## 反馈

遇到问题，先在托盘右键选择“退出”再重新打开。仍能复现的话，欢迎[提交 Issue](https://github.com/caoshuo2003/wordside/issues)，写明 WordSide 版本、所在的应用和操作步骤；截图请遮住私人信息。

[开发指南](docs/DEVELOPMENT.md) · [贡献约定](CONTRIBUTING.md) · [路线图](docs/ROADMAP.md) · [更新记录](CHANGELOG.md)
