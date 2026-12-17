# 五子棋（`fengyegf.gomoku`）

在 Telegram 私聊里与 AI 下 10×10 五子棋。棋盘直接使用 Telegram Rich Message 的
`inputPageBlockTable` 表格，灰白棋格交替；每个棋格都是可点击的 `richTextButton`，
状态用引用块、棋谱用可展开引用，操作按钮使用 `inputPageBlockButtonRow` 原生回调按钮。

## 使用

- `/gomoku` 或 `/gomoku new`：开始新对局，玩家执黑先手，AI 执白。
- **直接点击棋盘上的空位落子**，AI 会立即应手并刷新原棋盘。
- `/gomoku undo`：撤回玩家上一手和 AI 的应手。
- `/gomoku resign`：认输。
- `/gomoku help`：查看帮助。
- 棋盘下方按钮：`新对局`、`悔棋`、`认输`；对局结束后只保留 `开始新对局`。

## 限制

- **仅私聊**：命令只登记 `private` 作用域，群聊和频道中的消息会被忽略；
  转发到群里的棋盘按钮也只会提示“仅支持私聊”。
- 棋格落子依赖客户端支持 Rich Message 表格中的 `richTextButton`。较新的 Android
  与桌面客户端可用；若某个客户端版本不支持表格内按钮，棋格可能只能显示、无法点击。
- 每个私聊同一时间保留一局，内存态保存；插件或宿主重启后棋局会丢失。
- 富消息表格与回调按钮需要当前 FuyuBot 宿主的 TDLib 1.8.70+，并建议使用
  支持 Rich Messages 的较新 Telegram 客户端。

## 架构

- `src/game.rs`：10×10 棋盘、五子连珠判定、悔棋、认输和启发式 AI。
- `src/render.rs`：TDLib 富消息 JSON 渲染（表格棋格回调按钮、引用块、可展开棋谱、操作按钮行）。
- `src/transport.rs`：命令回复、富消息编辑、callback 应答与 simplify 信封解析。
- `src/worker.rs`：私聊过滤、消息/回调路由与单局状态机。
- `src/lib.rs`：插件生命周期、订阅与 `/gomoku` 命令表登记。

## 构建与验证

```powershell
cargo test -p fuyubot-plugin-gomoku --offline
cargo build -p fuyubot-plugin-gomoku --offline
cargo fmt --all --check
```

打包：

```powershell
cargo build --release --locked -p fuyubot-plugin-gomoku
python scripts/package.py --plugin gomoku --platform windows-x86_64
```

产物是 `dist/fengyegf.gomoku-0.1.0-windows-x86_64.zip`，包内入口为
`bin/gomoku.dll`。
