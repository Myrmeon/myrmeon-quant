"""Localized display strings. Runtime identifiers and financial amounts stay unchanged."""

import streamlit as st

ENGLISH = dict(
    line.split("|", 1) for line in """
运行总览|Trading Overview
策略中心|Strategies
市场数据|Market Data
账户资产|Accounts & Assets
订单成交|Orders & Fills
量化研究|Research
系统状态|System status
设置 · 账户安全|Account Security
未提供|Unavailable
未知|Unknown
是|Yes
否|No
运行中|Running
已安装|Installed
Worker 就绪|Worker ready
已停止|Stopped
已拒绝|Rejected
授权到期|Authorization expired
已成交|Filled
已撤单|Cancelled
已完成|Completed
部分成交|Partially filled
待确认|Pending
当前范围暂无记录。|No records in this scope.
字段|Field
读数|Value
当前范围未提供已核实的读数。|No verified value is available for this scope.
当前范围未提供有效的金额读数。|No valid monetary value is available for this scope.
策略|Strategy
当前范围暂无可读取的策略部署。|No strategy deployments are available in this scope.
{creator}（由 Parent 标注）|{creator} (attributed by Parent)
恢复中|Recovering
已连接|Connected
运行策略|Running strategies
当前控制范围|Current control scope
已报告市场|Reported markets
Reader 场所 / 产品|Reader venue / product
未结订单|Open orders
组合表现|Portfolio performance
已实现损益|Realized P&L
{strategy} · 账务版本 {revision}|{strategy} · financial revision {revision}
组合净值、收益率与历史曲线需要同币种估值及核实的收益分母。当前读接口未提供这组数据。|Portfolio equity, returns and history require same-currency valuations and a verified return denominator. These data are unavailable.
市场连接|Market connections
场所|Venue
产品|Product
Reader 会话|Reader session
当前控制连接未返回 Reader 会话。|The control connection returned no Reader sessions.
本范围暂无已报告的 Reader 会话。|No Reader sessions have been reported in this scope.
已登记策略|Registered strategies
版本|Version
创建者|Creator
提交主体|Submitting principal
模式|Mode
收益率|Return
状态|Status
尚未取得原生策略目录。|Native strategy catalog unavailable.
当前范围暂无已登记策略。|No registered strategies in this scope.
为当前 Paper 范围配置操作者控制入口后，可发出策略 STOP。|Configure the operator control connection for this Paper scope to issue a strategy STOP.
操作者入口需要独立的本机操作口令。|Operator access requires a separate local passphrase.
命令 {command} · Paper · {scope}|Command {command} · Paper · {scope}
Gateway 已确认策略 STOP，持久回执已返回。|Gateway confirmed the strategy STOP and returned a durable receipt.
Gateway 已关闭写入边界，持久回执尚未确认。|Gateway closed the write boundary. A durable receipt is pending.
控制服务拒绝本次 STOP。|The control service rejected this STOP.
STOP 结果未知。刷新可查策略当前状态，原命令不会自动重发。|STOP outcome unknown. Refresh to check the strategy status. The command will only be resent on request.
当前策略状态已报告为停止。|The current strategy status is stopped.
停止 Paper 策略 {strategy} · {scope}|Stop Paper strategy {strategy} · {scope}
操作者口令|Operator passphrase
确认停止所选 Paper 策略|Confirm STOP for the selected Paper strategy
用原命令编号重试|Retry with the original command ID
停止所选策略|Stop selected strategy
需要操作者口令和当前策略的明确确认。|Enter the operator passphrase and confirm the selected strategy.
按已登记创建者筛选|Filter by registered creator
全部策略|All strategies
策略详情|Strategy details
审批主体|Approving principal
创建者引用|Creator reference
Economic Core · 按策略和报价资产|Economic Core · strategy and quote asset
净值曲线与收益率需要经过核实的估值和收益分母。|Equity history and returns require verified valuation and a return denominator.
**资本与未决责任**|**Capital and unresolved obligations**
实盘或模拟账户|Execution account
风险域|Risk domain
未决订单|Unresolved orders
UNKNOWN 订单|UNKNOWN orders
配置分配资产|Configured allocation asset
金额|Amount
资产|Asset
可用|Available
已预留|Reserved
待结算|Pending settlement
**关联 MCP 提交任务**|**Linked MCP submission task**
MCP 提交者|MCP submitter
MCP 任务|MCP task
运行与授权|Runtime and authorization
Worker 会话|Worker session
运行状态|Runtime status
授权代次|Authorization generation
授权截止|Authorization expiry
市场|Market
标的|Instrument
部署标识|Deployment identifiers
安装编号|Installation ID
策略清单摘要|Manifest SHA-256
Paper 操作者控制|Paper operator control
市场订阅|Market subscriptions
数据别名|Data alias
通道|Channel
规则版本|Rules version
连接代次|Connection generation
连续性|Continuity
场所事件时间|Venue event time
本地接收时间|Local arrival time
可用时间|Available at
新鲜度使用 available_at 口径，历史覆盖在量化研究中按数据集查看。|Freshness uses available_at. Check Research for each dataset’s historical coverage.
执行盘口|Execution order book
盘口标的|Order book instrument
买盘|Bids
卖盘|Asks
价格|Price
数量|Quantity
盘口可用时间 {available} · 连接代次 {generation}|Book available at {available} · connection generation {generation}
当前尚无可展示的执行盘口。|No execution order book is available.
Reader 连接与覆盖|Reader connections and coverage
订阅源|Subscription source
会话|Session
已接收快照|Cuts received
缺口|Gaps
最近序号|Latest sequence
盘口变化时刻、PING/PONG 与 RTT 仅在原生查询提供观测时展示。|Book change time, PING/PONG and RTT require native observations.
上一页|Previous page
下一页|Next page
账务版本 {revision} · 从第 {first} 条开始|Financial revision {revision} · starting at row {first}
策略资产明细|Strategy asset details
账户|Account
待结算负债|Pending settlement liability
账务版本 {revision} · 原生策略分账|Financial revision {revision} · native strategy subledger
持仓|Positions
现货成本|Spot cost
永续开仓价|Perpetual entry price
保证金|Margin
费用|Fees
报价资产费用|Quote-asset fees
策略 {strategy}|Strategy {strategy}
其他费用资产|Other fee assets
已发生费用|Incurred fees
记录|Records
订单|Orders
成交|Fills
逻辑订单|Logical order
场所订单|Venue order
方向|Side
累计成交|Cumulative fills
预留资金|Reserved capital
执行状态|Execution status
原生成交|Native trade
成交量|Filled quantity
费种|Fee asset
场所发生时间|Venue occurrence time
{mode} · 策略 {strategy} · 以原生状态与累计成交字段为准。|{mode} · Strategy {strategy} · Native status and cumulative fills.
已登记数据集|Registered datasets
数据集|Datasets
格式|Format
来源|Source
尚未取得 MCP 数据集目录。|MCP dataset catalog unavailable.
当前范围暂无数据集。|No datasets in this scope.
查看数据质量|Inspect data quality
查询质量|Query quality
研究任务与结果|Research tasks and results
MCP 任务编号|MCP task ID
查询任务|Look up task
请输入现有的 MCP 任务编号。|Enter an existing MCP task ID.
任务|Task
类型|Type
结果|Outcome
原因|Reason
结果摘要|Result digest
最后更新|Last updated
查看回测结果|View backtest result
运行模式|Run mode
授权范围|Authorized scope
Gateway 写入状态|Gateway write status
恢复代次|Recovery epoch
恢复状态|Recovery status
Journal 背压|Journal backpressure
账务版本|Financial revision
角色|Role
关联策略|Associated strategy
排队帧|Queued frames
等待输入年龄|Oldest queued input
会话与队列指标来自当前 Trading Service 控制回执。|Session and queue values come from the current Trading Service response.
运行、故障与恢复|Runtime, faults and recovery
观察时间|Observed at
事件|Event
影响范围|Affected scope
观察或原因|Observation or reason
当前范围暂无可核实的诊断事件。|No verifiable diagnostic events in this scope.
未取得已配置的原生管理诊断。|Configured native diagnostics are unavailable.
Reader 会话关闭|Reader session closed
Reader 订阅登记|Reader subscription registered
Trading Service 已观测到会话退出，进程原因未知|Trading Service observed the session close. Process cause unknown.
交易服务已接受订阅声明|Trading Service accepted the subscription declaration.
市场基线恢复待核实|Market baseline recovery unverified
服务启动观察|Service startup observed
账务恢复获批|Economic recovery approved
账务恢复被拒|Economic recovery refused
未确认恢复|Recovery unconfirmed
账务恢复需要授权|Economic recovery requires authorization
账务恢复已禁用|Economic recovery disabled
已观察|Observed
断开|Disconnected
已开始|Started
已重启，恢复待核实|Restarted, recovery unverified
已确认恢复|Recovery confirmed
订单责任|Order responsibility
发生时间|Occurred at
已观察到退出|Exit observed
已中断|Interrupted
已重新连接，恢复待核实|Reconnected, recovery unverified
已核实推进|Progress confirmed
已阻断|Blocked
已证实未发送|Proven not sent
场所原生成交|Native venue fill
模拟成交|Simulated fill
有诊断行尚不能核实。|Some diagnostic rows could not be verified.
服务会话|Service session
Journal 推进|Journal progress
场所迟到成交|Late venue fill
进程故障|Process fault
公共行情连接|Public market feed
会话结束，原因未知|Session ended, cause unknown
Journal 会话断开|Journal session lost
本地握手已核验|Local handshake verified
持久前缀推进已核验|Durable prefix advance verified
成交已由 Economic Core 安装|Fill installed in Economic Core
私有场所请求未授权|Private venue request unauthorized
行情连接代次已推进|Market connection generation advanced
新代次盘口已送达服务|New-generation book reached the service
失败|Failed
最近已核实推进|Last verified progress
账务恢复已确认|Economic recovery confirmed
账务恢复已确认，Gateway 写入仍关闭|Economic recovery confirmed. Gateway writes remain closed.
账务恢复尚未完成|Economic recovery incomplete
Paper 策略 STOP|Paper strategy STOP
操作者指令|Operator command
持久 STOP 已确认|Durable STOP confirmed
持久回执待核实|Durable receipt unverified
本机账户凭据|Local account credentials
环境|Environment
脱敏范围|Masked scope
连接核验|Connection verification
更新时间|Updated at
当前模式暂无已配置的凭据。|No credentials are configured for this mode.
通过已安装的本机 myrmeon-control credentials 入口配置账户。浏览器只显示脱敏状态。|Use the installed local myrmeon-control credentials command to configure accounts. The browser displays masked status.
交易授权|Trading authorization
当前视图|Current view
当前视图允许真实资金的账户数|Real-money accounts in this view
凭据管理入口|Credential management
本机操作者|Local operator
MCP 研究入口|MCP research access
已配置|Configured
未配置|Unconfigured
账户连接核验和资金授权均以实际控制结果为准。|Connection verification and funding authorization reflect the actual control results.
免口令访问仅适用于本机监听地址。|Password-free access requires a loopback listener.
已配置的工作台访问口令须至少 32 个字符。|The configured workbench passphrase must contain at least 32 characters.
锁定工作台|Lock workspace
刷新当前页面|Refresh current page
正在刷新|Refreshing
此版本暂无已记录的运行。|No runs have been recorded for this version.
运行记录|Run history
记录内容|Observation
本页完整记录|Full records on this page
本地行情记录暂不可读。|Local market records are unavailable.
已记录 {count} 条|{count} recorded events
当前可见范围内没有本地数据集。|No local datasets are visible here.
数据质量|Data quality
进入本机工作台|Open local workbench
工作台访问口令|Workbench passphrase
进入|Sign in
口令未通过验证。|The passphrase did not match.
工作台导航|Workbench navigation
刷新|Refresh
当前策略部署已变化。请重新打开当前版本。|The active deployment changed. Select the current version.
所选 Paper 策略标识无效。|The selected Paper strategy ID is invalid.
操作者控制配置与所选 Paper 范围不符。|Operator control configuration does not match the selected Paper scope.
MCP 没有返回这项查询，或当前授权不允许读取。|MCP returned no result or access was denied.
尚未为工作台配置 MCP 研究主体和授权。|Configure a research principal and MCP grant for the workbench.
当前控制范围没有提供这项读取。|This read is unavailable in the current control scope.
当前无法读取本地 MCP 研究服务。|The local MCP research service could not be read.
当前无法连接本地控制服务。|The local control service could not be reached.
控制服务未提供策略目录。|The control service did not return a strategy catalog.
控制服务未返回当前模式和范围的状态。|The control service returned no status for this mode and scope.
控制服务未返回所选策略的读数。|The control service returned no data for the selected strategy.
本地控制配置不可用，或运行模式与配置不符。|Local control configuration is unavailable or does not match the selected mode.
本地管理诊断暂不可读。|Local management diagnostics could not be read.
本机凭据状态不可用。|Local credential status is unavailable.
此运行模式尚未配置本地控制连接。|No local control connection is configured for this mode.
没有可读取的策略标识。|No strategy identifier is available to query.
Core 接受指令|Core accepted decision
订单已登记|Order installed
已发送|Sent
场所写入已开始|Venue write started
订单已交付传输|Handed off to venue transport
确认未发送|Confirmed not sent
可能已发送|Possibly sent
传输写入失败|Transport write failed
停止请求关闭传输|Transport closed by stop request
撤单写入已开始|Cancellation write started
撤单已交付传输|Cancellation handed off
撤单可能已发送|Cancellation possibly sent
确认撤单未发送|Cancellation confirmed not sent
传输受理|Transport acknowledged
场所已受理|Venue accepted order
订单状态未知|Order state unknown
成交入账|Fill applied
部分成交入账|Partial fill applied
已记录撤单指令|Cancel request recorded
场所已撤单|Venue cancelled order
订单已终结|Order reached terminal state
订单最终成交|Order fully filled
订单被拒|Order rejected
订单已过期|Order expired
已释放预留|Reservation released
对账事件入账|Reconciliation applied
观察到恢复事件|Recovery observation
同标的行情|Market for this instrument
行情视图|Market display
盘口|Order book
K 线|Candlesticks
K 线周期|Candlestick interval
刷新 K 线|Refresh candles
公开 K 线暂不可用。|Public candlesticks are temporarily unavailable.
当前市场没有可核实的 K 线。|No verifiable candlesticks are available for this market.
K 线缺口|Candlestick gap
K 线缺口：{count} 段，图中以底色标出。|Candlestick gaps: {count}. Shaded areas mark missing intervals.
查询时点|As of
已载范围 {start} 至 {end}|Loaded range {start} to {end}
复位图表|Reset chart
滚轮缩放，拖动平移。|Scroll to zoom and drag to pan.
成交方向|Trade side
逐笔成交|Individual fills
较早成交标记|Earlier fill markers
后续成交标记|Later fill markers
本地成交标记暂不可读。|Local fill markers are temporarily unavailable.
{time} · {origin} · {side} · 价 {price} · 量 {qty} · 订单 {order} · 成交 {trade}|{time} · {origin} · {side} · price {price} · quantity {qty} · order {order} · fill {trade}
三角标记来自已读取的确认成交。相同位置的悬浮提示保留逐笔明细。|Triangles represent confirmed fills already read by the workspace. Hover at overlapping points to see every fill.
另外 {count} 笔见明细|See the table for {count} more fills
成交标记明细|Fill marker details
场所成交|Venue fill
开盘时间 (UTC)|Open time (UTC)
开盘价|Open
最高价|High
最低价|Low
收盘价|Close
已收盘|Closed
未收盘|Open candle
最右一根未收盘，数值以本次查询为准。|The rightmost candle is still open. Values are from this request.
行情源事件时间|Market source event time
Reader 物理接收时间|Reader physical receive time
场所业务时间|Venue business time
场所回报接收时间|Venue report receive time
Core 逻辑时间|Core logical time
Journal 记录时间|Journal recording time
模拟场所|Simulated venue
时间显示为 UTC，精确到毫秒。回放仅显示其已记录的来源和逻辑可用时间。|Times use UTC and millisecond precision. Replay shows recorded source and logical availability times.
时间显示为 UTC，精确到毫秒。Journal 记录时间来自数据库，首次读到时间来自工作台。|Times use UTC and millisecond precision. Journal records its database timestamp, and the workspace records first observation.
策略缺少可核实的市场标识。|The strategy has no verified market identity.
最新成交价|Latest trade price
盘口参考成交价|Book reference trade price
盘口序号|Book sequence
等待首次有界 Journal 读取。|Waiting for the first bounded Journal read.
本次已补读一批已提交事件。还有历史时，点击刷新继续。|A batch of committed events was recovered. Use Refresh to continue if history remains.
策略安装范围已变化或登记文件不可用。请刷新并重新选择策略。|The installation changed or the registry is unavailable. Refresh and select the strategy again.
Journal 序号或游标无法核实。已停在最后确认的位置。|The Journal sequence or cursor could not be verified. The view remains at the last verified position.
Journal 当前不可读。连接恢复后点击刷新，继续上次核实的位置。|The Journal is unavailable. After reconnecting, refresh to resume from the last verified position.
另一个工作台标签正在读取订单。请稍后刷新。|Another workbench tab is reading orders. Refresh again shortly.
本地订单索引不可读或无法写入，已暂停补读。|The local order index is unreadable or unwritable. Catch-up is paused.
较早事件|Earlier events
后续事件|Later events
最近事件|Latest events
查看所选策略的行情与订单|View the selected strategy’s market and orders
收起行情与订单|Hide market and orders
刷新行情与订单|Refresh market and orders
读取订单与成交快照|Read order and fill snapshots
没有已读取的同标的行情。|No market data has been read for this instrument.
策略学习记录|Strategy learning records
读取最近学习记录|Read latest learning records
来源为本机 Worker 已写入的轨迹，时间取记录逻辑时间。|Source is the trace written by the local Worker. The timestamp is the record's logical time.
实例|Instance
模型版本|Model version
最近损失|Latest loss
本进程训练次数|Training fits in this process
待处理标签|Pending labels
记录时间|Recorded time
此安装的轨迹尾部暂无学习记录。|No learning record in this installation's recent trace.
本地学习记录不可读。|Local learning records are unreadable.
部分订单事件缺少本安装的因果记录，归属未确认，未纳入轨迹。|Some order events lack a verified link to this installation and were omitted.
Journal 序号|Journal sequence
首次读到时间|First observed at
当前范围暂无已提交的订单事件。|No committed order events in this scope.
策略订单轨迹|Strategy order timeline
本策略没有已配置的 Journal 只读连接或可验证的安装边界。|No read-only Journal connection or verified installation boundary is configured for this strategy.
刷新时按持久 Journal 顺序补读。首次读到时间由工作台记录。|Refresh reads durable Journal events in sequence. The workbench timestamps first observation.
订单与成交快照|Order and fill snapshots
回测|Backtest
模拟交易|Paper
实盘|Live
已替换|Superseded
买入|Buy
卖出|Sell
选择运行实例|Select a run
运行实例|Run
运行实例目录|Strategy runs
控制范围|Control scope
当前环境|Current environment
当前筛选范围暂无运行实例。|No strategy runs match the current filters.
市场筛选|Market filter
所有市场|All markets
状态筛选|Status filter
所有状态|All statuses
执行环境|Execution environment
所有环境|All environments
尚未配置策略实例来源。|No strategy run sources are configured.
打开回测|Open Backtest
管理主体|Management principal
此实例已替换。目录保留历史安装记录；当前账本和订单轨迹不归属此实例。|This installation was superseded. Its archived record remains available. The current ledger and order timeline belong to the current installation.
实例损益|Run profit and loss
账户资产与持仓|Assets and positions
无法将当前账本归属到所选安装。|The ledger cannot be attributed to the selected installation. Run-level balances, positions, and returns are unavailable.
运行实例来源配置不可用。|The run sources configuration is unavailable.
此运行实例没有可验证的当前数据边界。|This run has no verifiable current data scope.
控制服务未返回所选运行实例的读数。|The control service did not return data for the selected run.
运行实例已变化或不属于当前控制范围。请刷新目录。|The run changed or is outside the current control scope. Refresh the directory.
查看此策略版本的回测|Open backtests for this strategy version
开盘|Open
最高|High
最低|Low
收盘|Close
报价资产|Quote asset
筛选|Filters
诊断详情|Diagnostics
回测历史暂时无法读取。|Backtest history is temporarily unavailable.
部分运行来源不可用。|Some run sources are unavailable.
暂无可查看的策略或运行。|No strategies or runs are available.
新建回测|New backtest
策略版本|Strategy version
当前研究身份下未找到该回测。|This backtest was not found for the current research identity.
行情连续性|Market continuity
按编号查询研究任务|Find a research task by ID
诊断|Diagnostics
设置|Settings
连接状态|Connection status
行情时间与来源|Market timestamps and source
运行来源|Source
发送已停止|Order sending stopped
无法确认当前发送状态。|Current send status is unavailable.
当前实例暂时无法读取订单历史。|Order history is unavailable for this run.
""".strip().splitlines()
)


def tr(message: str, **fields) -> str:
    localized = ENGLISH.get(message, message) if st.session_state.get("workbench-language") == "English" else message
    return localized.format(**fields) if fields else localized
