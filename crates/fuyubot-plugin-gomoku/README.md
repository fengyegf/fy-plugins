# 五子棋（`fengyegf.gomoku`）

在 Telegram 私聊里与 AI 下 10×10 五子棋，或在群里和另一位群友轮流对弈。
棋盘直接使用 Telegram Rich Message 的 `inputPageBlockTable` 表格，灰白棋格交替；
每个棋格都是可点击的 `richTextButton`，状态用引用块、棋谱用可展开引用，
操作按钮使用 `inputPageBlockButtonRow` 原生回调按钮。

## 使用

### 私聊（人机）

- `/gomoku` 或 `/gomoku new`：开始新对局，玩家执黑先手，AI 执白。
- **直接点击棋盘上的空位落子**，AI 会立即应手并刷新原棋盘。
- `/gomoku undo`：撤回玩家上一手和 AI 的应手。
- `/gomoku resign`：认输。
- `/gomoku help`：查看帮助。
- 棋盘下方按钮：`新对局`、`悔棋`、`认输`；对局结束后只保留 `开始新对局`。

### 群聊（双人）

- `/gomoku`：发起一局。棋盘以一条**独立的新消息**发出（不引用命令消息），
  引用块显示“本场对局由 X 发起，等待接受”，棋盘此时不可点击，下方只有
  `✅ 接受棋局` 和 `✖️ 取消`。发完棋盘后会尝试删除触发它的 `/gomoku` 命令消息，
  没有删除权限时忽略失败，不影响棋局。
- 任何其他人点 `✅ 接受棋局` 即成为白棋，引用块变为“本场对局由 X 发起，对战 Y”，
  棋盘恢复可点。发起人自己不能接受，已有人接受后其他人再点会被拒绝。
- 双方**轮流**点棋盘空位落子；没轮到你时点击会弹窗提示，棋子不会被落下。
- 棋盘下方按钮：`悔棋`（只能撤回自己刚下的那一手）、`认输`。
- 对局结束后只剩 `开始新对局`，由任意一位参与者点击即可开下一局，
  棋盘重新进入等待接受。
- 棋盘创建后 **60 秒内无人接受**，自动销毁棋局并删除棋盘消息。
- 对局结束后 **30 秒内无人操作**，自动删除这条棋盘消息并释放该会话。

### 共同规则

- 一个会话（私聊或群）同一时间只存在一局；已经有进行中的棋局时再发 `/gomoku`
  会收到提示而不是覆盖。
- 每个回调都带对局 ID，旧棋盘消息的按钮点了只会提示“这是一条旧棋局消息”。
- 状态保存在内存里，插件或宿主重启后棋局丢失。

## 限制

- 棋格落子依赖客户端支持 Rich Message 表格中的 `richTextButton`。较新的 Android
  与桌面客户端可用；若某个客户端版本不支持表格内按钮，棋格可能只能显示、无法点击。
- 群聊里只支持两人对弈；不参与这局的人点击落子会被拒绝。
- 群聊里“开始新对局”“悔棋”“认输”只对本局参与者生效；对弈进行中不提供重置按钮。
- 富消息表格与回调按钮需要当前 FuyuBot 宿主的 TDLib 1.8.70+，并建议使用
  支持 Rich Messages 的较新 Telegram 客户端。

## 架构

- `src/game.rs`：10×10 棋盘、五子连珠判定、悔棋、认输、双人落子与启发式 AI。
- `src/render.rs`：TDLib 富消息 JSON 渲染（等待接受/对弈两种棋盘、引用块、
  可展开棋谱、操作按钮行，回调数据带对局 ID）。
- `src/transport.rs`：命令回复、新消息发送、富消息编辑、删除消息、callback 应答、
  用户展示名解析与 simplify 信封解析。
- `src/worker.rs`：消息/回调路由、私聊人机与群聊双人状态机、
  等待 60 秒与结束 30 秒清理、命令消息删除。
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

产物是 `dist/fengyegf.gomoku-0.1.1-windows-x86_64.zip`，包内入口为
`bin/gomoku.dll`。
