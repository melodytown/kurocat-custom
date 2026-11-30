# KuroCat · 照片捏猫定制版

> 基于 [qianyiai/KuroCat](https://github.com/qianyiai/kurocat)（MIT）的定制分支：在原版「3D/2D 透明桌面打字猫」之上，加了**用一张宠物照片生成桌面形象**的完整闭环，以及一个**全参数可视化捏脸面板**。

<p align="center">
  <img src="./docs/custom/pet.png" alt="KuroCat 桌面宠物" width="360" />
</p>

从上游 **v5.1.7** 分叉。原版能力（3D/2D 双引擎、65%/108 键、输密码捂眼、OBS 透明源、MCP 捏猫、AI 编程伴侣联动等）全部保留，详见[上游 README](https://github.com/qianyiai/kurocat)。

### 效果对照：同一张照片 → 桌面形象

<table>
  <tr>
    <th width="50%">原照片</th>
    <th width="50%">生成的桌面形象（3D）</th>
  </tr>
  <tr>
    <td align="center" valign="middle"><img src="./docs/custom/tabby-photo.jpg" alt="狸花猫原照片" width="330" /></td>
    <td align="center" valign="middle"><img src="./docs/custom/tabby-pet.png" alt="生成的狸花猫桌面形象" width="265" /></td>
  </tr>
  <tr>
    <td align="center"><sub>狸花猫，白围兜 + 虎斑纹 + 环尾</sub></td>
    <td align="center"><sub>保留：<code>tabby</code> 花纹与条纹色、白围兜、环尾、黄绿眼；简化为桌宠的卡通比例</sub></td>
  </tr>
</table>

> 这一对图是真实跑出来的：照片经菜单上传 → Pi Agent 读图 → 生成 `CatSkinConfig` → 上屏，中途没有手工调参。
> 模型：**`deepseek-v4.1-flash-1017`**。

---

## ✨ 这个分支新增了什么

### 1. 照片 → 桌面形象（菜单里一条龙）

右键小猫 → **外观 → 角色外观 → 📷 用照片生成形象**：选一张照片、起个名字，点「生成并上屏」，剩下的全自动。

<p align="center">
  <img src="./docs/custom/menu-photo.png" alt="用照片生成形象：上传、命名、进度条" width="420" />
</p>

流程：

1. 前端把照片缩到 768px 以内导成 PNG，`save_pet_photo` 存到 `%APPDATA%\kuro-cat-pet\pet-photos\`（只保留最新一张）
2. App 自己拉起一个**无头 Pi Agent**（`pi -p … --mode json`），工具白名单只放行 3 个 MCP 工具：`get_pet_photo_request` / `get_cat_schema` / `upsert_cat`
3. Agent 通过 MCP 把照片**当图片读进去**（不是读几个颜色值），再写出 `CatSkinConfig` 并激活
4. 进度条按 Agent 真实调用推进：`agent_start` 16% → 读照片 36% → 查参数 56% → 写皮肤 82% → 上屏 92% → 完成 100%，可随时取消

> 为什么是"App 拉起 agent"而不是"服务端通知 AI"：MCP 是客户端拉、服务端应，KuroCat 作为 server 无法把提示语推给一个闲置的客户端。所以自动执行必须由 App 自己 spawn 进程，再让它回头调本机 MCP。
>
> 没装 Pi Agent 时会自动退回「复制提示语」流程：把这句话发给任何已连接 KuroCat MCP 的 AI（Claude Code / Cursor / Claude Desktop…）效果一样。

#### 执行器与大模型

| 角色 | 是什么 |
| --- | --- |
| 执行器 | **Pi Agent**（`pi -p … --mode json --no-session`），由 KuroCat 以无 shell 方式拉起（`node.exe …/dist/cli.js`），只放行 3 个 MCP 工具，5 分钟超时、可取消 |
| 大模型 | **由你本机 pi 配置决定**。本次对照用的模型是 **`deepseek-v4.1-flash-1017`**，可在 `~/.pi/agent/settings.json` 的 `defaultModel` / `defaultProvider` 切换 |
| KuroCat 自己 | 不内置任何模型，只负责存照片、提供 MCP 工具（`get_pet_photo_request` / `get_cat_schema` / `upsert_cat`）、校验参数、落盘与热更新上屏 |

模型只做两件事：**看图总结特征**（毛色/花纹/耳型/眼色）、**输出一份符合 schema 的参数 JSON**；参数合法性由 Rust 侧 `sanitize_and_validate_cat` 再校验一遍（颜色格式、取值范围、斑点上限等），不合格会直接拒绝。

> ⚠️ 照片会随推理请求发送到**你在 pi 里配置的那个模型服务**。想让照片不出本机，就把 pi 指向本地部署的模型（如 Ollama / LM Studio 的 OpenAI 兼容端点）。

### 2. 提示当前连的是哪个 AI

面板状态行会显示 `（已连接：pi 1.3.0）`。数据来自 MCP `initialize` 的 `clientInfo`，取最近 15 分钟内活动过的客户端。

### 3. 自定义皮肤可删除

自定义皮肤右边多一个 `×`：**点一次**变红显示「确认?」（4 秒内有效），**再点一次**才真正删除；删的正是当前上屏那只时自动回退到内置小黑猫。内置皮肤没有删除入口（不会误伤）。

<p align="center">
  <img src="./docs/custom/menu-delete.png" alt="自定义皮肤的删除入口" width="420" />
</p>

### 4. 全参数可视化捏脸面板（独立单文件）

`kurocat-sculpt-panel.html`，双击用浏览器打开即可，直连本机 MCP（`127.0.0.1:27420`）：

- **65 个参数控件**（19 个滑杆 + 35 个颜色位 + 7 个下拉 + 4 个开关）：轮廓（脸型/下颌/头宽/胖度）、耳朵（形状/大小/间距/外倾）、眼睛（大小/高宽比/间距/位置/倾角/眼皮/瞳型）、五官（鼻/嘴/眉/胡须）、腮红、毛色与斑纹位
- **斑点编辑器**：在画布上点一下就能改 `x/y`，`rx/ry/透明/颜色` 在表里调（坐标规则：head/body 是 −1…1 归一化，rx/ry 是画布像素，3D 上限 16 片）
- 改完点「应用并上屏」，桌面上的猫 0.4 秒热更新；支持导出/导入 JSON、一键切 2D/3D

<p align="center">
  <img src="./docs/custom/sculpt-panel.png" alt="KuroCat 捏脸面板" width="760" />
</p>

### 5. 其他小改动

- 新文案补齐 **5 种语言**（zh-CN / zh-TW / en-US / ja-JP / ko-KR），并有单测守着 key 与占位符一致性。
- `start-dev.bat`：Windows 一键开发启动（自动补 `%USERPROFILE%\.cargo\bin`，缺依赖时先 `npm ci`）。
- 新增 Rust 单测：照片请求的存盘/替换/坏数据拒绝、pi 事件→进度映射、MCP 客户端识别。

---

## 🚀 本地运行

前置：Node.js 18+、Rust（`cargo`，Windows 需 MSVC 生成工具 + Windows SDK）。

```bash
npm ci
npm run tauri:dev      # 开发（Vite 热更新 + Tauri 窗口）
npm run tauri:build    # 打包
```

Windows 上也可以直接双击仓库根目录的 `start-dev.bat`（会补上 `%USERPROFILE%\.cargo\bin` 再启动）。

## 🔌 照片生成的前置条件

| 条件 | 检查方式 |
| --- | --- |
| KuroCat 的 MCP 扩展开着 | 右键菜单 → 系统 → MCP 扩展（默认端口 27420） |
| 本机装了 Pi Agent | `pi --version`；找不到会退回"复制提示语"模式 |
| Pi 能看见 kurocat MCP | `~/.pi/agent/mcp.json` 里要有 `kurocat`（可在菜单里"复制 MCP 配置"） |

## 🎨 皮肤存哪

- 自定义皮肤：`%APPDATA%\kuro-cat-pet\cats.json`（macOS：`~/Library/Application Support/kuro-cat-pet/cats.json`）
- 设置：同目录 `settings.json`
- 上传的照片：同目录 `pet-photos/`（只留最新一张，随时可删）

## ⚠️ 已知限制

- 进度百分比是**按 MCP 调用**推进的近似值，不是 token 级精确进度；单个任务 5 分钟超时会被强制结束。
- 「已连接哪个 AI」依赖客户端上报 `clientInfo`，且只保留最近一次 `initialize` 的客户端。
- 照片分析质量取决于所连接的 AI 模型；本地不内置任何模型，纯离线时该功能不可用（此时只能用捏脸面板手动调）。
- 生成结果是"卡通化的近似"：分层毛色（如金渐层的毛尖渐层）、复杂花纹分布无法完全还原，只能靠 `furColor`/`furSecondaryColor`/`spots[]` 尽量逼近。
- 同一个模型两次生成可能不完全一致（非确定性），想复现请把结果导出为 JSON 存档。

## 📄 许可证与归属

- 本仓库基于 [qianyiai/KuroCat](https://github.com/qianyiai/kurocat)（作者 Kevin Hao），沿用 **MIT License**，见 [LICENSE](./LICENSE)。
- 上游 README 的英文/日文/韩文版本仍在 `README.*.md`，原中文 README 存档为 `README.upstream-zh.md`；本分支只维护本文件。
- 大肥鱼（鲸鱼娘）等第三方素材的授权声明见 `src/assets/dafeiyu/LICENSE-MIT.txt` 及上游 README。

---

<details>
<summary>English summary</summary>

A customized fork of [KuroCat](https://github.com/qianyiai/kurocat) that adds a photo-to-pet workflow: pick a photo from the right-click menu, and a headless **Pi Agent** reads it through KuroCat's own MCP server (`get_pet_photo_request` → `upsert_cat`) while a progress bar tracks the real tool calls. The vision step is whatever model your local pi is configured with — the comparison in this README was generated with **`deepseek-v4.1-flash-1017`**. Note that the photo is sent to that model endpoint, so point pi at a local model if the photo must stay on-device. Also includes a standalone full-parameter sculpt panel (`kurocat-sculpt-panel.html`) and two-step deletion for custom skins. Everything from upstream is untouched; MIT licensed.

</details>
