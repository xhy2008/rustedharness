# 工具测试手册

这份文档回答一个问题：**改动了某个工具之后，怎么证明它的每一种用法都还成立。**

脚本是唯一的事实来源，本文件解释矩阵为什么长这样、每条用例怎样才算"好"：

```
script/tool-test.py       # 111 条用例，约 140 秒，失败退出码 1
script/live-tool-test.py  # 14 条用例，真模型（见第 11 节）
script/fake-openai.py     # 既能当模型，也能当 SearXNG（--searxng-port）
```

## 0. 一句话

```bash
cargo build -p rustedharness-cli && python3 script/tool-test.py
```

`111/111 通过` 即全绿。常用：

```bash
python3 script/tool-test.py --list            # 列出全部用例
python3 script/tool-test.py --area patch      # 只跑一个工具
python3 script/tool-test.py --keep            # 保留桩与工作区，手工复查
```

## 1. 为什么走 `run --json` 而不是浏览器

工具是 agent 的一部分，不是 UI 的一部分。`rustedharness run --json "<prompt>"` 会
**一行一个 JSON 事件**打印出来，包括 `tool_call`（工具名 + 参数）和 `tool_result`
（`ok` / `content` / `metadata`），跑完一个回合就退出。于是每条用例就是：

```
用户消息：call {"name": "grep", "arguments": {"pattern": "beta"}}
  → 桩 provider 把它变成一个 tool_call
  → harness 真的执行 grep
  → 脚本断言 tool_result 与磁盘上的文件
```

浏览器测试（`script/web-ui-test.py`）只验证"工具事件怎么显示"；工具**行为**在这里测，
两者不重复。

## 2. 桩 provider 的 `call` 协议

`script/fake-openai.py` 按 prompt 首词选场景。工具测试只用 `call`：

| 写法 | 行为 |
| --- | --- |
| `call {"name":"glob","arguments":{"pattern":"**/*.rs"}}` | 执行这个工具，拿到结果后再回一段文本 |
| `call [{...},{...}]` | 按顺序执行，**一次回合调用一个**，等前一个结果回来再发下一个 |
| 参数里的 `"$pid"` | 替换成上一条 tool 消息里报告的 pid（为了测 `await`） |

为什么要"一次一个"：真实模型看不到结果就无法决定下一个调用，而 `await(pid=…)` 的 pid
只能从 `bash run_in_background` 的结果里读出来。桩模仿这个顺序，于是**一个回合内**可以
测"启动后台进程 → 等它"。

`--searxng-port` 让同一个进程在另一个端口回答 `/search?q=…`：`empty` 返回空结果，
`boom` 返回 500，其它返回三条固定结果。`web_search` 与 `read <url>` 因此不需要网络。

## 3. 工作区与配置

`/tmp/rh-tool-test/`（每次运行重建）：

| 路径 | 用途 |
| --- | --- |
| `ws/src/main.rs` | 多行 Rust 文件：锚点、行号、`lsp` 名字索引、`grep`/`glob` |
| `ws/src/second.rs` | 多文件编辑的第二个文件 |
| `ws/notes.txt` | 三行文本：单行替换、范围替换、插入、删除 |
| `ws/no-newline.txt` | 没有结尾换行：append 补换行、patch 保持原样 |
| `ws/empty.txt` | 0 行文件 |
| `ws/big.txt` | 40 万字节单行：`max_bytes` 截断 |
| `ws/binary.bin` | NUL 字节：`E_BINARY` |
| `ws/tiny.png` / `ws/huge.png` | 64×48 图片 / 4500 万像素图片 |
| `ws/ignored.txt` + `.gitignore` | grep/glob 遵守忽略规则 |
| `ws/.hidden.md` | grep/glob 跳过隐藏文件 |
| `cfg/config.json` | `search.backend=searxng` 指向桩；`shell.maxOutputBytes=200 KiB`；`lsp.requestTimeoutMs=800` |
| `cfg/models.json` | provider 指向 7497 的桩 |
| `deny.json` | `denyTools: ["write"]`，用于 `E_TOOL_DENIED` |
| `stub.log` | 每个请求体（JSON 行）+ 一行 HTTP 访问日志 |

**每个用例开始都会清空 `ws/`** 并重写上面的文件，所以用例之间不会互相污染。

## 4. 断言方式

一条用例声明期望，脚本逐项比较：

| 字段 | 含义 |
| --- | --- |
| `ok` | `tool_result.ok` 的期望值（默认 true）。工具**执行成功但命令失败**仍为 true（`bash exit 3`） |
| `code` | `content` 里必须出现某个 `E_*` |
| `has` / `absent` | `content` 中必须/不得出现的子串 |
| `meta` | `metadata` 的子集匹配 |
| `files` / `missing` | 回合结束后磁盘上的精确内容（或 `("~", 子串)`） |
| `calls` | 一个回合内的多个调用 |
| `log` | 桩进程收到的最后一个请求体里必须出现的子串（例如图片真的作为 `image_url` 发出） |
| `verify` | 自定义检查（例如溢写文件确实存在且 > 130 KiB） |
| `config` | 换一份配置（deny 用例） |

参数会先做一次往返比较：`tool_call.arguments` 必须与用例里的 `arguments` **完全一致**
（`$pid` 会被替换成真实数字），这样"参数被悄悄改写/丢弃"也能被测出来。

## 5. 覆盖矩阵

下面就是全部 102 条用例。每个工具一节，"用法"列对应 schema 里的字段。

### 5.1 `read`（16）

| 用法 | 用例 | 好 | 坏 |
| --- | --- | --- | --- |
| `path` 文件 | 窗口：offset/limit | 只含 `2#`~`3#`，`4#` 不出现 | 返回整份文件 |
| `raw=true` | raw | 无 `line#anchor\|` 前缀 | 仍带前缀（复制到 patch 会坏） |
| `path` 目录 | 目录 | `entries`、目录带 `/` | 当文件读，报 E_IO |
| 空文件 | 空文件 | `0 lines`，ok | E_OUT_OF_RANGE |
| — | 不存在 | `E_NOT_FOUND` | 返回空内容当成功 |
| — | 二进制 | `E_BINARY` | 把乱码塞进上下文 |
| `offset` | 超出末尾 | `E_OUT_OF_RANGE` | 静默返回空 |
| `offset+limit` | 窗口 | metadata `start`/`end` 正确 | 偏移一位 |
| `max_bytes` | max_bytes | `byte limit reached`，`truncated=true` | 忽略上限返回 400 KB |
| `path` 图片 | 图片 | `[image] 64x48` + metadata `kind=image`；请求体里有 `image_url` | 只给一句说明，模型看不到图（曾经的 bug） |
| `path` 超大图 | 超大图 | `E_IMAGE_TOO_LARGE` | 解码 40 MP 把内存吃光 |
| `path` 越界 | `/etc/passwd` | `E_PATH_ESCAPE` | 读到工作区外 |
| `path` URL | URL 读成 markdown | `kind=url` | 当本地路径解析失败 |
| `prompt` | URL 提炼 | 走压缩模型后返回文本 | 忽略 prompt |
| URL + 文件参数 | `limit` 与 URL 同用 | `E_INVALID_ARGUMENT`，指明哪些参数只对文件有效 | 静默忽略（模型以为参数生效了） |
| 缓存 | 同回合第二次 | `cache_hit=true` | 每次都重新抓取 |
| 单行超长 | max_bytes 截断单行 | `[line truncated at max_bytes]` | 整行 400 KB 直接返回，`max_bytes` 形同虚设（曾经的 bug） |

`prompt` 是唯一的 URL 提炼开关：给了就用**压缩模型**回答它，不给就返回 markdown。
`compactModel` 留空时压缩模型就是主模型，所以网页抽取也会走主模型——这一点写在了
`/settings` 的压缩模型说明里。

原先还有 `use_compact_model` 和 `cache_ttl` 两个参数，它们是死参数——前者只在同时给了
`prompt` 时才生效（等于"给了问题但别答"），后者没人传过（缓存固定 900 秒）——已删除。
URL 上的 `offset`/`limit`/`raw`/`max_bytes` 现在直接报错而不是静默忽略：一个 URL 是
一次抓取，不是文件窗口。

### 5.2 `write`（6）

| 用法 | 用例 | 好 | 坏 |
| --- | --- | --- | --- |
| 新文件 + 缺失父目录 | 新建 | `created`，文件内容一致 | 报 E_IO |
| 已存在、无 overwrite | 追加 | `文件已存在，内容已追加`、`starting line: 4`，旧内容保留 | 静默覆盖（丢用户数据） |
| 末尾无换行 | 追加补换行 | `no trailing newline\ntail\n` | 粘成一行 |
| `overwrite=true` | 覆盖 | `overwrote`，内容完全替换 | 追加而不是替换 |
| `path` 是目录 | 目录 | `E_IS_DIR` | 在目录里建文件失败得含糊 |
| `denyTools` | 被拒绝 | `E_TOOL_DENIED`，磁盘无文件 | 仍然写盘 |

### 5.3 `patch`（29）

一个形状：`{path, pos, end, lines}`，四个字段全部必填。`lines: []` 就是删除，
所以没有 `op`、没有 `remove`、也没有单独的 `replace` 工具。

| 用法 | 用例 | 好 | 坏 |
| --- | --- | --- | --- |
| 单行 | 单行替换 | 返回 diff，文件变 | 行号错位 |
| `pos..end` | 行范围替换 | 3 行变 2 行 | 只改第一行 |
| 插入 = 把该行写回再加一行 | 插入 | 新行在原行之后，原行不动 | 插反 / 覆盖原行 |
| `lines: []` | 删除 | 该行消失 | 留下空行 / 报错 |
| 同一 path 两条 | 同文件两处改动 | 两条都生效，自下而上 | 第二条覆盖第一条 |
| 多文件 | 一次调用 | 两个 diff，两个文件都变 | 只改第一个 |
| 多文件有失败 | 全或无 | 整批拒绝，第一个文件也没变 | 半改（最危险） |
| 锚点 `"12#AB"` | 读到的锚点可直接用 | 断言通过、文件变 | 锚点被当成行号 |
| `pos` 与 `end` 都带锚点 | 锚点验证 pos..end | 两行合成一行，长度 -1 | 只校验 `pos`，`end` 随便写 |
| `end` 锚点写错 | end 锚点不对 | `E_STALE_ANCHOR`，文件不变 | 范围照改 |
| 插入时带锚点 | 插入时锚点依然有效 | 新行插在第 4 行之后 | 插错位置 |
| `grep --anchors=true` 的 `path:N#AB\|` | grep 的锚点能直接喂给 patch | 直接改中那一行 | 两个工具算出不同锚点 |
| 返回的 `--- Anchors a-b ---` | 返回的锚点能继续用 | 第二次用新锚点成功 | 表里是补丁前的内容（见 §10） |
| 读到补丁之间文件被改 | 文件被改过 | `E_STALE_ANCHOR` | 按内容漂移改错行 |
| `edit.anchorWidth=3` | anchorWidth=3 | 3 字符锚点可解析、可校验 | 写死 2 字符 |
| 过期锚点 | `E_STALE_ANCHOR` | 整批拒绝，文件不变 | 按行号硬改 |
| `pos` 非法 | `pos: "abc"` | `E_INVALID_PATCH` | panic / 改到第 1 行 |
| 行号越界 | `E_INVALID_PATCH` | 拒绝，报出 `1..=3` | 越界写 |
| `end < pos` | 反向范围 | `E_INVALID_PATCH` "ends before it starts" | 静默删掉一段 |
| 同一行两条 | `E_OVERLAP` | 拒绝 | 后一条覆盖前一条 |
| 范围重叠 | `E_OVERLAP` | 拒绝并说明合并 | 部分生效 |
| `files: []` | 空批 | `E_INVALID_PATCH` | 报成功 |
| 空文件 | 无行可寻址 | `E_INVALID_PATCH`，提示改用 `write` | panic / 建出第 1 行 |
| `lines` 带 `#VB\|` | 原样写入 | 文件里**真的**出现 `#VB\|beta` | 偷偷剥掉（掩盖模型错误） |
| 没有结尾换行的文件 | 保持 | 仍无结尾换行 | 补上换行（无意义 diff） |
| 二进制文件 | `E_BINARY` | 拒绝 | 把乱码当文本改 |
| `path` 是目录 | `E_IS_DIR` | 拒绝 | 建文件失败得含糊 |
| `dry_run=true` | 干跑 | `dry_run`、文件不变、`changed` 元数据 | 仍然写盘 |
| 内容相同 | 无改动 | `no changes`，`changed=false` | 报告改了 |

注意倒数第五行：**`lines` 逐字节写入，不剥 `12#AB|` 前缀**。2B 模型经常把 `read`
的前缀抄进 `lines`，我们不去"修"它——剥掉等于把模型的错误藏起来，而工具是它自己把
拿到的字节写进文件。这条用例锁住的就是"不增加容错"的决定。

### 5.4 `grep`（14）

| 用法 | 用例 | 好 | 坏 |
| --- | --- | --- | --- |
| `pattern` | content | `notes.txt:2:beta line two` | 只给文件名 |
| `anchors=true` | 锚点 | `notes.txt:2#AB\|` | 锚点与行号错位 |
| `output_mode=files_with_matches` | — | 只有路径 | 混入内容 |
| `output_mode=count` | — | `path:N` | 逐行输出 |
| `case_insensitive` | — | 小写也命中 | 大小写敏感 |
| `context` | — | 上下文行用 `-` 分隔 | 没有上下文 |
| `limit`/`offset` | 翻页 | 第 2 条起、只 1 条 | offset 被忽略（先确认顺序！） |
| `glob` | — | 只有 `.rs` | 忽略 glob |
| `literal=true` | 元字符 | `fn main(` 当字面量命中 | 当正则解析（`E_INVALID_PATTERN`，曾经的 bug） |
| 空 pattern | — | `E_INVALID_ARGUMENT` | 匹配所有行 |
| 坏正则 | — | `E_INVALID_PATTERN` | panic |
| `.gitignore` / 隐藏文件 | — | `ignored.txt`、`.hidden.md` 不出现 | 搜索噪音 |
| `offset` 超总数 | — | `no matches` | 报错 |
| 无匹配 | — | `no matches`，`matches=0` | 返回空字符串 |

### 5.5 `glob`（5）

| 用法 | 用例 | 好 | 坏 |
| --- | --- | --- | --- |
| `pattern` | `**/*.rs` | 两个文件，`files=2` | 漏文件 |
| `path` + `limit` | 作用域 | 只有作用域内、`returned=1` | 越过作用域 |
| `path` + `**/` | 直接子文件 | 仍能匹配 | 作用域下静默为空 |
| 坏 `pattern` | — | `E_INVALID_GLOB` | panic |
| 无匹配 | — | `(no files matched)` | 空输出 |

### 5.6 `bash` / `await`（10 + 3）

| 用法 | 用例 | 好 | 坏 |
| --- | --- | --- | --- |
| 成功 | — | `exit_code: 0` + 输出 + `--- stats ---` | 丢输出 |
| 非零退出 | `exit 3` | `exit_code: 3`，`ok=true` | 当成工具失败 |
| `timeout_ms` | 超时 | `status: timeout` | 永远挂着 |
| `run_in_background` | 后台 | `pid:` + `background=true` | 前台阻塞 |
| 空 `command` | — | `E_INVALID_ARGUMENT` | 执行空串 |
| ANSI | 颜色 | 只剩文本 | 转义序列进上下文 |
| `\r` 进度 | — | 只剩最后状态 | 每个状态一行 |
| cwd | `pwd` | 工作区路径 | 落到 `/` |
| `capture=raw` | — | metadata 有 base64 | 空 |
| 超大输出 | 溢写 | `too large to return` + 文件存在 > 130 KiB | 截断丢掉头部 |
| `await pid` | 完成 | `status: exited` + 输出 | 拿不到退出码 |
| `await` 超时 | — | `status: running`，进程仍活着 | 杀进程或阻塞 |
| `await input` | 原始模式读一个字节 | `sent_bytes: 1` + `key 1b`（ESC 直达） | 行规程把 ESC 吞掉 |
| `await` 未知 pid | — | `E_UNKNOWN_PID` + `live_pids` | panic |

`await` 必须与 `bash` 在**同一个回合**：后台进程属于启动它的那个进程，`run` 一退出就
被清理。桩的 `"$pid"` 替换就是为这个准备的。

`input` 是**原样写进 pty 的字节**，不解析按键名：`\r` 是回车、`\u001b` 是 ESC、
`\u0003` 是 Ctrl-C，方向键是 `\u001b[A`，粘贴是 `\u001b[200~…\u001b[201~`（JSON 的转义
就是键盘）。用例用 `tty.setraw` 关掉行规程，否则 ESC 会停在终端的行缓冲里、
根本到不了程序——这也是"发了按键却像没反应"最常见的原因。写完会等 150 ms 再快照，
否则截到的是按键之前的屏幕。

`await` 可以**并行**：不带 `input`（或 `input` 为空串）时它只是一次读屏，和别的 `await`、
和读类工具同一个组；带 `input` 就是往别人的终端里打字，那个程序可能因此改工作区，
所以它是屏障，单独成组。想等两个后台进程，就在同一条消息里写两个 `await`。

### 5.7 `mission`（4）

只有两件事：一条目标、以及它有没有达成。

| 用法 | 用例 | 好 | 坏 |
| --- | --- | --- | --- |
| `goal`+`done=false` | 声明目标 | `status: in progress` | 直接标成完成 |
| `goal`+`done=true` | 达成 | `status: done` | 仍然在催办 |
| 空 `goal` | — | `E_INVALID_ARGUMENT` | 存下一条空目标 |
| 缺 `done` | — | `E_INVALID_ARGUMENT` | 默认 false 混过去 |

### 5.8 `lsp`（16）

无语言服务器时全部走名字索引（`match=name-based`），这也是 CI 里的默认路径。

| 用法 | 用例 | 好 | 坏 |
| --- | --- | --- | --- |
| `document_symbols` | — | 列出 `main`/`helper` | 空 |
| `hover`+`line`+`column` | — | 有摘要 | 忽略行列 |
| `definition` / `type_definition` / `implementation` / `references` | 各一条 | 返回位置（name-based） | 抛错 |
| `workspace_symbols`+`symbol` | — | 命中 `helper` | 忽略查询 |
| `call_hierarchy` | — | name-based 结果 | panic |
| `diagnostics` | 无服务器时走名字索引 | 说明名字索引结果 | 伪造一份 `no diagnostics` |
| 写文件后的诊断段 | `lsp.enabled=false` | **完全不出现**（连标题都没有） | 没有服务器却写"no diagnostics" |
| `rename` 预览 | — | `preview`，文件不变 | 直接写盘 |
| `rename apply=true` | 无服务器 | 仍不改写 | 半套用 workspace edit |
| 缺 `path` / 缺 `line` / 缺 `symbol` | 各一条 | `E_INVALID_ARGUMENT` | 默认值走错分支 |
| `install` 缺 `server` | — | `E_INVALID_ARGUMENT` | 猜一个服务器 |
| `path` 是目录 | — | `E_INVALID_ARGUMENT` | 按目录查符号 |

`install`（带 server）会弹下载同意并**真的联网**，因此不在自动用例里，见第 8 节。

### 5.9 `web_search`（7）

| 用法 | 用例 | 好 | 坏 |
| --- | --- | --- | --- |
| `query` | — | 表格含标题/URL | 空 |
| `allowed_domains` | — | 只剩 `example.com` | 忽略过滤 |
| `blocked_domains` | — | 去掉 `example.com` | 忽略过滤 |
| `num_results` | — | 条数受限 | 全返回 |
| 无结果 | — | `no results`（不报错） | 报错 |
| 后端 500 | — | 工具失败，错误可读 | 静默返回空 |
| 空 `query` | — | `E_INVALID_ARGUMENT` | 发空查询 |

### 5.10 注册表（1）

| 用法 | 用例 | 好 | 坏 |
| --- | --- | --- | --- |
| 未知工具名 | `move` | `E_UNKNOWN_TOOL` + 可用列表 | 静默成功 |

## 6. 错误码清单（工具侧）

| code | 出现处 | 自动化 |
| --- | --- | --- |
| `E_INVALID_ARGUMENT` | 参数缺失/形状错、空 pattern、空 command、空 goal、空 query | 是 |
| `E_UNKNOWN_TOOL` | 注册表没有这个名字 | 是 |
| `E_TOOL_DENIED` | `denyTools` | 是 |
| `E_PATH_ESCAPE` | 解析后在工作区外 | 是 |
| `E_NOT_FOUND` | 文件不存在 | 是 |
| `E_IO` | 读写失败（例如追加到非 UTF-8 文件） | 否（难以稳定构造） |
| `E_IS_DIR` | write 目标是目录 | 是 |
| `E_BINARY` | read 非 UTF-8 / 含 NUL | 是 |
| `E_IMAGE_TOO_LARGE` | 超过 40 MP | 是 |
| `E_OUT_OF_RANGE` | read 的 offset 超出末尾 | 是 |
| `E_INVALID_PATTERN` / `E_INVALID_GLOB` | 正则 / glob 编译失败 | 是 |
| `E_INVALID_PATCH` | 行号越界、`end` 在 `pos` 前、锚点格式错、空文件 | 是 |
| `E_STALE_ANCHOR` | 锚点与磁盘不符 | 是 |
| `E_OVERLAP` | 两个编辑覆盖同一范围 | 是 |
| `E_NOOP_LOOP` | 连续三次相同补丁 | 否（需要三段对话） |
| `E_UNKNOWN_PID` | await 一个不存在的 pid | 是 |
| `E_LSP_*` | 服务器缺失/崩溃/需要同意 | 部分 |

## 7. 这一轮抓到的三个真 bug

都不是"确认现状"，而是用例先红、代码后改：

1. **`grep` 的 `literal=true` 根本不字面**。`grep-regex` 的 `build_literals` 是给"已经
   转义好的多模式"用的，它**不转义**输入，于是 `fn main(` 仍被当正则解析并报
   `E_INVALID_PATTERN`。改用 `RegexMatcherBuilder::fixed_strings(true)`，一个模式即可。
2. **单行文件的 `max_bytes` 形同虚设**。截断循环只在"已经输出过至少一行"后才执行
   `break`，所以第一行无论多长都会整行返回——一个 400 KB 的压缩 JS 能直接吃掉上下文。
   现在单行超预算时按预算切开并标 `[line truncated at max_bytes]`。
3. **图片从来没有送到模型**。`read` 把图片放进 `ToolOutput.images`，agent 也把它拼成了
   `user_with_images`，但 `Provider::body_with` 是**手写**请求体，只写 `content` 字符串，
   完全忽略 `images`；页面/会话里那句 `[image] …` 说明一切正常，模型其实只看到一句说明。
   修复：`body_with` 在有图片时发 content parts；顺手删掉从未被调用、却让人以为
   "序列化会处理"的 `impl Serialize for ChatMessage`；补了一条直接断言请求体的测试。

## 8. 这套用例测不了什么

| 测不了 | 原因 | 怎么补 |
| --- | --- | --- |
| 真语言服务器的精确结果与 `rename apply=true` | CI 无服务器 | 本机装 `rust-analyzer` 后重跑 `--area lsp`，`match` 会变成 `lsp-precise` |
| `lsp install` / `restart` 的下载流程 | 会真的联网下载 | 手动 `rustedharness run --json` 观察 `download_consent`；拒绝路径会得到 `E_LSP_CONSENT_DECLINED` |
| `E_IO`（追加到非 UTF-8 文件） | 需要构造只读/非 UTF-8 目标，跨平台不稳 | 手动：`printf '\xff' > f` 后 `write` 追加 |
| `E_NOOP_LOOP` | 需要同一文件连续三次相同补丁 | 手动两轮对话，或加一条多回合用例 |
| URL 缓存的过期（固定 900 秒） | 一个回合内等不到过期 | 临时把 `CACHE_TTL_SECS` 改成 1，隔两秒再读 |
| 真实 provider 的图片支持差异 | 桩不校验图片 | 用真 key 读一张图，确认模型描述得出内容 |
| MCP 工具（`mcp__server__tool`） | 需要外部 MCP 服务 | 起一个 `mcp.json` 后手动跑 `call` |
| Windows 上的 `powershell` 工具名 | 工具名随 shell 变化 | 在 Windows 跑同一套，用例里的 `bash` 换成 `powershell` |
| chase 注入（回合结束目标未达成） | 需要多回合 | 单测 `an_unfinished_mission_is_chased_until_it_is_done`；手动：`mission` 声明目标后直接停，看下一回合前的提醒 |
| 压缩（达到阈值后摘要） | 需要真实长上下文 | 手动，或专门的 `compaction` 测试 |

## 9. 用真模型跑一遍（llama.cpp）

上面的用例把"调用什么工具"交给桩，证明工具本身对。另一半是"模型会不会正确调用"，
这只能在真模型上测：

```bash
# 1. 起一个 OpenAI 兼容服务（这里是 llama.cpp + MiniCPM5-2B Q8_0）
cd /home/user/llama-bin-cuda
./llama-server -m /home/user/MiniCPM5-2B-Q8_0.gguf -c 8192 -ngl 99 \
    --host 127.0.0.1 --port 8080 --jinja --alias minicpm5-2b

# 2. 让它读工具、调工具
python3 script/live-tool-test.py --base-url http://127.0.0.1:8080/v1 --model minicpm5-2b
```

`--jinja` 是必须的：工具调用走聊天模板，没有它 llama-server 不会返回 `tool_calls`。
脚本自己写 `models.json` / `config.json`（`contextWindow` 默认 8192，可用
`RH_LIVE_CTX` 改），每个用例前重建工作区，并设 `agent.maxTurns=8`——小模型会在一个
它不理解的工具上反复重试，不设上限就会把上下文撑爆、一次跑好几分钟。

判定标准：

- **必须**：用例关心的那个工具被调用了，且它的调用成功；
- **允许**：模型额外读一次文件确认自己的修改（`write` 后 `read` 是正常行为）；
- **只看自己的工具**：模型跑偏后去 `bash` 里乱试而失败，不算这个工具的错；
- `soft=True` 的用例失败只打 `warn`，不影响退出码——`patch` 的三条就是这种：让 2B
  模型自己读锚点、填 `pos`/`end`/`lines`，它经常填不全，但工具本身由 `tool-test.py`
  的 29 条覆盖。

### 9.1 当前结果（14 条用例）

MiniCPM5-2B（Q8_0，P104）：**12/14 通过，约 86 秒**，两条 `patch` 是 `warn`：

| 用例 | 结果 |
| --- | --- |
| 锚点改一行 | warn：它把 `pos`/`end` 都填成 `4#VB`，却把"插入"的写法套在"改成"上，第 4 行后面多出一行（真引擎里换一条 prompt 也能给出正确的单行替换，但 `lines` 里会带上 `#VB\|` 前缀） |
| 锚点改一段 | warn：9-10 行确实合并成一行 `}`，但顺手多删了一行（`end` 填成了 11） |
| 锚点删一段 | ok：`lines: []` 一次成功 |

也就是说：**删除会了，范围合并勉强，最基础的"改一行"仍不稳**。`glob` / `read` /
`grep` / `write` / `bash` / `mission` / `lsp` 全部一次成功。

这一节的数字随模型和描述变化，改 schema 或描述后必须重跑。

每次请求约 4k token（系统提示 + 工具 schema），llama.cpp 的前缀缓存让后续请求命中
96–99%。

### 9.2 旧 `edit` 形状下抓到的问题（已随形状一起消失）

这一节保留的是**历史**：下面前两条针对的 `EditOpArgs` 已经不存在了，但结论仍然成立—
—它们是 `patch` 只留一种形状的理由。

1. **可选的内容字段 + `Option` + `unwrap_or("")` = 静默删除**。模型只写了
   `{"op":"replace_text","oldText":"beta line two"}`（键名写错或没写），`new_text` 是
   `Option`，`unwrap_or("")` 把匹配到的文本换成空串，还返回 `ok: true`。
2. **`pos` 对所有 op 都标成必填**。`replace_text` 不需要行号，模型只能瞎填一个数字；
   改成可选之后，行编辑反而漏掉 `pos`。同一份 schema 里两种不兼容的必填集合，怎么排
   都是错的——这也是现在"一个形状、四个字段全必填"的由来。
3. **`pos` 里粘贴整行 `read` 输出**。`read` 打印 `2#TK|beta line two`，模型把整段塞进
   `pos`，锚点解析直接报错。现在 `PosSpec::parse` 在 `\|` 处截断，只取锚点前缀。
4. **上下文超限的报错不可读**。llama.cpp 返回 `{"error":{"code":400,"message":…}}`，
   `code` 是数字，而 `async-openai` 只接受字符串，于是用户看到的是
   `failed to deserialize api response: error:invalid type: integer 400 …`。
   现在从错误体里取出 `message`，显示成 `HTTP 400: request (8289 tokens) exceeds the
   available context size (8192 tokens), try increasing it`（`provider::readable_error`）。

5. **小模型在语法约束下会把字段"省掉"**。llama.cpp（vLLM / Ollama 同理）在给出 `tools`
   时会用 schema 构造 JSON 语法约束解码：schema 里只有 `op` 是必填，于是模型写出
   `{"op":"replace_text","pos":"2#TK"}` 就合法地结束了——`lines`/`newText` 根本不会出现。
   同一个请求走 `/completions`（不套语法）时，模型输出的是**完整**的
   `{"op":"replace_text","oldText":"beta","newText":"BETA"}`。也就是说：报错不是模型
   不知道，而是 schema 没逼它写。修法试过两种，结论写在下面。

6. **锚点本身模型能读对，是 patch 造不出来**。`read` 打印 `3#VB|const LIMIT: usize = 42;`，
   2B 模型能把 `3#VB` 原样放进 `pos`——这部分工作正常；它做不到的是同一个 edit 里再给出
   `lines[]`，于是会把 4 个"半个补丁"塞进同一个 `edits` 数组，被
   "replace_text must be the only edit"（新措辞）拒掉。这是模型能力问题，锚点链路由
   `tool-test.py` 的 7 条用例覆盖。顺手把 `replace_text` 两个字段都缺时的报错改成
   "requires oldText and newText"，一次说清。

### 试过但没有采用的修法：每个 op 一个 `oneOf` 分支

把 `edits[]` 的元素从"7 个可选字段的对象"改成"每个 op 一个分支，各自 `required`"：

```json
"items": {"oneOf": [
  {"required": ["op", "pos", "lines"], "properties": {"op": {"enum": ["replace"]}, ...}},
  {"required": ["op", "pos"],          "properties": {"op": {"enum": ["delete"]}, ...}},
  {"required": ["op", "oldText", "newText"], "properties": {"op": {"enum": ["replace_text"]}, ...}}
]}
```

`replace_text` 的调用立刻变完整（2B 和 9B 都能给出 `oldText` + `newText`），代价是
**语法会挑最短的分支**：两个模型都开始选 `delete`（只要 `op` + `pos`），并且在真机上
`notes.txt` 被删空、`src/main.rs` 少了两行。让"改成"变成了"删掉"，这是比报错更糟的
结果，所以这个 schema **回退了**。

结论：`delete` 这种"字段最少"的分支对贪心的小模型是诱饵。宁可保留扁平 schema 让调用
被 `E_INVALID_PATCH` 拒绝（**文件不动**），也不要让它用错误的 op 成功。

顺带确认不是 bug 的：`cache_hit_pct` 显示 99% 是真的，llama.cpp 会跨请求复用前缀缓存
（同一个系统提示 + 工具 schema 约 4k token）。

## 10. 怎么确认"能测出好坏"

改坏一处，跑对应区域，应该变红：

| 改坏什么 | 应该失败 |
| --- | --- |
| `grep` 用回 `build_literals` | grep · literal |
| `read` 去掉单行截断分支 | read · 单行超长 |
| `body_with` 不写 content parts | read · 图片（`log` 断言） |
| 关掉锚点校验（`if false && actual != expected`） | patch · end 锚点不对 + 过期锚点 + 文件被改过（三条同时红） |
| 返回的锚点表用编辑前的内容算 | patch · 补丁返回的锚点能继续用于下一次 |
| `patch` 先写盘再校验 | patch · 多文件里一个越界则全都不写 |
| `write` 默认覆盖 | write · 已存在时追加 |
| `bash` 不净化 ANSI | bash · ANSI 颜色 |
| `mission` 忽略 `done` | mission · 完成后状态变 done |
| 溢写阈值改成无限 | bash · 超大输出 |

新增用例时照这个思路写：**先说清楚哪个真实缺陷会让它红**。

## 11. 加用例的坑

- **一个回合一次调用**：桩按 `tool_call_id` 推进；写多个调用时顺序就是你写的顺序。
- **`await` 的 pid 只能同回合**：跨回合后台进程已经随进程退出被清理。
- **`stub.log` 里有两种行**：`{...}` 请求体和 `http "POST …"` 访问日志，取最后一条
  JSON 才是请求体。
- **grep 的 `flat` 顺序按文件名字典序**，不是按行号跨文件；断言 `offset` 时要限定 `path`
  或先确认顺序（我第一版就写错了）。
- **`fmtTokens` 式的内部格式别猜**：断言 metadata 的数值，而不是拼好的字符串。
- **断言"服务端收到了什么"**：`log` / `files` / `metadata` 比 UI 文字可靠。
- **shell 输出是屏幕文本**：`yes | head -c 300000` 只有屏幕上留下的 ~20 KB，想测溢写得
  输出一行超长文本（见用例）。
- **测试配置会写进 `cfg/config.json`**，需要特殊配置的用例用 `config=` 指到另一份文件。

## 12. 为什么 schema 长这样（实测记录）

`patch` 的形状不是想出来的，是量出来的。方法：拿 harness **真实的系统提示 + 真实的
`read` 输出**（`src/main.rs: 14 lines` 那张锚点表），只替换工具定义，对同一个模型重复
采样，看它到底发出什么参数。

### 12.1 描述的最小充分集合（MiniCPM5-2B，每格 4 次）

| 描述版本 | 改一行 | 改 7-8 行 | 插入 | 删 2-4 行 |
| --- | --- | --- | --- | --- |
| 一句话（"replace lines pos..end with lines"） | 4/4 | 0/4 | 3/4 | 0/4 |
| 写清 pos/lines/`[]`/files | 4/4 | 0/4 | 3/4 | 0/4 |
| 上面 + 两个 JSON 示例 | 4/4 | 0/4 | 4/4 | 0/4 |
| 上面 + **`end` 必填**（单行就重复同一行） | **4/4** | **4/4** | **4/4** | **4/4** |

`end` 从可选改成必填，是唯一一次"一行 schema 改动同时救活范围编辑和删除"。
可选的 `end` 模型永远不写，于是它只会改一行。

### 12.2 大模型不会贴 `#VB|` 前缀，但会乱填 `end`

同一张真实锚点表，5 个用例 × 3 次采样：

| 模型 | `lines` 带 `N#AB\|` 前缀 | 5 个用例（改一行/复述/插入/改多行/删除） |
| --- | --- | --- |
| MiniCPM5-2B（本地） | **3/3**（凡是从 read 抄来的行必贴） | 改一行、改多行、删除结构正确（改一行的内容带 `#VB\|`）；**插入 3/3 写错**：`end` 对了，但 `lines` 只放新行，等于把原行覆盖掉 |
| DeepSeek-V4.1-Flash | 0/15 | 15/15（描述里加插入示例之前：插入 3/3 把 `end` 写成 `"ilyn"`、`" legend"`、`" Terraria"`，早前还有一次写成中文 `"后者"`） |
| Qwen3.8-27B | 0/15 | 15/15 |
| MiMo-V2.6-Flash | 0/15 | 15/15 |
| Hy4-flash | 0/15 | 15/15（有一轮被 429 限流，数据不完整，未计入） |

两条结论：

1. **贴前缀是小模型对"行长什么样"的模仿**，不是 schema 的问题：给它一张没有锚点列的
   `read` 表（`3: text`），2B 会自己写出 `["3#OTHER"]`——数字来自 read，`#` 来自描述。
   换分隔符（空格、制表符、方括号）只是把失败换个样子，所以**不剥、不修**，原样写入。
2. **`end` 乱写是"这个位置没有可抄的锚点"**。DeepSeek 在"插入"上编出 `"ilyn"`，
   而"插入"在当时是个例子里没写过的用法。加一条插入示例（重复该行 + 新行）后，
   DeepSeek 和 Qwen 都是 **15/15**。所以修法是补描述，不是加容错。

### 12.3 怎么复现

临时脚本（不在仓库里，够用一次）：拿 `/tmp/llama-req-060.json` 里抓到的真实请求当
模板，替换 `tools`，对 `POST /v1/chat/completions` 采样，逐条打印 `pos`/`end`/`lines`。
改任何工具的描述或 schema 之前先跑一遍，比改完再看结果便宜。

## 13. 描述能压到多短（实测边界）

### 13.0 用 caveman 的写法再压一轮（2026-11-29）

[caveman](https://github.com/JuliusBrussee/caveman) 的规则里能用在 schema 上的那几条：砍客套、
短词优先、冠词可省、一句一个意思、祈使句；**否定词（never/not/only/except）一个都不能省**，
数字、字段名、路径、错误码、JSON 示例原样保留，不用箭头，不自造缩写（`dir`、`cfg` 这类）。

按这套改完（10 个工具的 description + 字段 doc comment）：

| | 改前 | 改后 |
| --- | --- | --- |
| 工具定义字符 | 7962 | **7607**（−4.5%） |
| Qwen3.8-27B prompt token（实测） | 2761 | **2683**（−2.8%） |
| `live-tool-test.py` Qwen3.8-27B | 14/14 | **14/14** |
| `live-tool-test.py` DeepSeek-V4.1-Flash | 14/14\* | **14/14** |
| `tool-test.py` | 112/112 | 112/112 |

\* 改前 DeepSeek 那一轮 `write · 新建文件` 是因为用例要求文件内容**逐字节相等**，而模型写成了
`hello live model\n`。这是用例太严，不是 harness 的问题：改成"包含"后两边都是 14/14。

只有 4.5%，因为文本已经压过三轮（13819 → 8660）。caveman 自己的数据也指向同一结论：Adobe 的
论文发现**压缩 prompt 会让答案变差**，JetBrains 的 A/B 发现 agent 会话里绝大部分 token 是
代码和工具输出——所以它真正压的是"模型读到的东西"（日志、diff、JSON、测试输出），不是指令。
对 rh 来说这个杠杆已经做了：长输出溢写成日志文件、老回合压缩、压缩请求复用缓存前缀。
剩下能再省的就只有**工具数量**（10 个，比 pi 多 3 个）。



三轮压缩：系统提示 + 10 个工具定义 **13819 → 11321 → 9119 → 8660 字符**，同一份 prompt + tools
打给 Qwen3.8-27B 实测 **3474 → 2824 → 2782 → 2672 prompt token**（pi 是 2194，差 478）。
行为不变：`patch` 的 3 个 live 用例（改一行 / 改一段 / 删一段）Qwen3.8-27B 3/3、
DeepSeek-V4.1-Flash 三次 429 未跑成；MiniCPM5-2B 全套 **14/14**；`tool-test.py` 112/112。

### 13.1 只删"同一个事实说两遍"的部分

1. `patch` 的字段 doc comment 与工具描述重复 → 字段只留一句；
2. 系统提示第 2/3 条不再复述 `patch` 的字段规则（那是工具描述的事）；
3. `read` / `grep` 描述里的 `edit` 是改名漏下的过期引用，改成 `patch`；
4. schema 里的校验噪声：`format`/`minimum`/`maximum`/`default: null`，以及 `Option` 生成的
   `["string","null"]` 联合。模型不需要它们，而语法约束只会因此多出"可以输出 null"这条
   没人走的路（`tools/mod.rs::strip_validation_noise`）；
5. `lsp` 的 `op` 原来是三支 `oneOf`（枚举 + install + restart 各带说明），改成扁平枚举 +
   一句话说明，省 400 字符；
6. `todo`/`glob`/`await`/`bash`/`web_search`/`write` 去掉解释性从句。
7. 第三轮（8660 字符）：`Option<枚举>` 生成的是 `anyOf: [enum, {"type":"null"}]`，上一轮只
   收拾了 `["string","null"]` 这种写法，`anyOf` 那支漏网（`grep.output_mode` 里还在）。现在
   `strip_validation_noise` 把 null 分支摘掉并摊平枚举，`schema_keeps_only_what_a_model_needs`
   断言整个目录里不再出现 `anyOf`/`oneOf`。同时删掉几处"字段 doc 复述工具描述"的重复：
   `patch.files`/`patch.lines`、`grep.anchors`、`lsp.apply`、`todo.items`（合计约 450 字符）。

### 13.2 示例留几个：一个就够，但必须是 JSON

| `patch` 描述 | 字符 | Qwen3.8-27B | DeepSeek-V4.1-Flash |
| --- | --- | --- | --- |
| 三个示例（replace/insert/delete） | 1114 | 15/15 | 15/15 |
| **只留插入一个示例** | **875** | **15/15** | **15/15** |
| 用散文写清两种惯用法（无 JSON） | 713 | 15/15 | **插入 3/3 失败**：`pos` 写成 `" legend"` / `"holes"` |
| 无示例 | 699 | 15/15 | **插入 1/3 失败**：同上 |

结论：DeepSeek 需要**一个具体的 JSON 形状**来锚定字段值，散文不管用；一个示例就够。

### 13.3 还能再压吗：剩下的差距是工具数量

| | rustedharness | pi |
| --- | --- | --- |
| 系统提示 | 1023 字符 | 2433（其中 1302 是它自己的文档路径） |
| 工具定义 | 7637 字符 / 10 个 | 5082 / 7 个 |
| 实测 prompt token | **2672** | **2194** |

差的 478 token 几乎全是 rh 多带的 4 个工具（`lsp` 1233 + `todo` 640 + `web_search` 569 +
`await` 357 ≈ 2799 字符 ≈ 700 token），而系统提示还比 pi 省了约 70。共有工具基本持平：
`grep` 953 vs 1107、`write` 425 vs 430、`glob` 298 vs `find` 667、`bash` 600 vs 543；
`read` 999 vs 684、`patch` 1498 vs pi edit 1179（差的全是描述，schema 反而更小）。

（`todo`→`mission` 与 `await.input` 之后：`mission` 定义 520 字符、`await` 660 字符，
取代原来的 `todo` 640 + `await` 357，净多约 180 字符；token 数没有重测，不编。）

按这个账，**剩下的唯一大杠杆是工具数量**，而每个工具都能说清为什么在：`lsp` 是精确符号/
诊断（没有服务器时退化成名字索引，仍然有用）、`mission` 驱动回合结束的 chase 提醒、
`web_search` 是唯一的上网入口、`await` 是后台进程的收尾。想再少，就是删能力，不是删字数。
用户已经可以用 `denyTools` 让某个工具**完全不进请求**——这是最省的一条路，`definitions()`
会按 deny 过滤。

### 13.4 `read` 的参数：5 个里 2 个是死的

| 参数 | 为什么在 | 现在 |
| --- | --- | --- |
| `raw` | 我们的 `read` 打 `行号#锚\|内容`，pi 不打锚点；原样取文本要靠它（也是"别把前缀抄进 `lines`"的解药） | 留 |
| `max_bytes` | 窗口上限可调；pi 固定 50 KB，我们默认 100 KB + 可要更少 | 留 |
| `prompt` | URL 提炼——pi 根本不能读 URL | 留 |
| `use_compact_model` | 只在同时给了 `prompt` 时才起作用（= "给了问题但别答"） | **删** |
| `cache_ttl` | 从没有人传过；缓存固定 900 秒 | **删** |

删掉两个死参数后 `read` 的 schema 从 1044 → 632 字符。

### 13.5 URL 不是文件窗口

`read` 拿到 `http(s)` 路径时，`offset`/`limit`/`raw`/`max_bytes` 直接回
`E_INVALID_ARGUMENT`，不再静默忽略（静默忽略等于告诉模型"参数生效了"，而它没生效）。
`prompt` 由**压缩模型**作答（`compactModel` 留空时就是主模型），是一次独立的、非流式的、
temperature 0 的调用，与主对话不共享 prefix，命中不了缓存。
