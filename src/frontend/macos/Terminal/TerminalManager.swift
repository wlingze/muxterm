import AppKit
import MuxtermChrome

/// 提供终端真正可用的 client 区域。Pane 标题栏属于原生 chrome，不能
/// 被计入 tmux / Runtime 的字符格，否则最下面几行会落到可见区域之外。
protocol TerminalClientContentSizing: AnyObject {
    var terminalClientContentSize: NSSize { get }
}

/// 管理多个 pane 对应的 `MuxTerminalView`，并把输出/输入接到 CoreBridge。
final class TerminalManager: TerminalInputHandler {
    private weak var bridge: CoreBridge?
    /// Stable Core workspace identity for shared-handle scenes.  `nil` keeps
    /// the legacy single-workspace bridge calls used by isolated test clients.
    private(set) var workspaceID: String?
    private var connectionTarget: TargetConfig?
    private(set) var backendStatus: UInt32 = WorkspaceBackendStatus.connected
    private var views: [UInt32: MuxTerminalView] = [:]
    /// 后端报告的 pane 字符格尺寸：视图创建时先按它 resize SwiftTerm 模型，
    /// 再喂快照/增量。否则模型默认 80 列，codex 的 93 列帧会折行、erase-up
    /// 行数对不上，输入内容逐帧滚出屏幕（1745）。
    private var expectedPaneSizes: [UInt32: (cols: Int, rows: Int)] = [:]
    /// 完整帧所用的后端格子。UI allocation 可以先触发下一次 resize，
    /// 但旧 observe full frame 仍必须在产生它的格子上解析。
    private var sourcePaneSizes: [UInt32: (cols: Int, rows: Int)] = [:]
    private var fontFamily: String
    private var fontSize: CGFloat
    private var lineSpacing: CGFloat
    private var columnSpacing: CGFloat
    /// 隐藏 Workspace 仍然消费 Core 事件，但不创建不可见的 AppKit/SwiftTerm
    /// view。已有 view 继续 feed PTY。
    private var viewCreationEnabled = true
    /// Workspace 切换的缓存绘制阶段禁止触碰远端 bridge。远端查询/写入
    /// 在串行 EventPump 边界恢复，切换栈只处理本地 Surface。
    private var bridgeQueriesEnabled = true
    /// Catalog runtime id for this scene (`tmux` / `shell` / `herdr`).
    /// Shared product handles keep constructor `backendType == "local"`.
    private let runtimeID: String?
    /// 已经完成过 Runtime seed 或首批 live PTY 的 pane。
    private var swiftTermSeeded = Set<UInt32>()
    /// 最近喂给终端的 UTF-8 片段（供 UITest / 状态栏无障碍查询）。
    private(set) var recentOutputSnippet: String = ""
    /// 上次入队到 PTY 的行列，避免无意义重复 resize。
    private var lastPtySize: [UInt32: (UInt16, UInt16)] = [:]
    /// bridge 查询暂停期间收到的 local PTY 尺寸；恢复后只提交每个 pane
    /// 的最后一帧，避免 Workspace 切换把 resize 事件堆到主线程。
    private var pendingPtySizes: [UInt32: (UInt16, UInt16)] = [:]
    /// bridge 暂停期间的用户输入。切换 Workspace 不应吞掉用户刚输入的
    /// 字节，恢复时按 pane 保持原顺序一次发送。
    private struct PendingInput {
        let paneId: UInt32
        let data: Data
        let errorKey: MuxtermTextKey
    }
    private var pendingInputs: [PendingInput] = []
    /// 大段粘贴的剩余切片。pane 在 Cmd-V 时钉死，后续切焦点不改目的地。
    private struct LargePaste {
        let paneID: UInt32
        let chunks: [Data]
        var next = 0
    }
    private var largePaste: LargePaste?
    /// 同一 pane 在大段粘贴期间的按键。插进括号粘贴中间会把这次粘贴拆开，
    /// 所以先攒着，整段写完再按原顺序发出。别的 pane 不拦。
    private var inputHeldForPaste: [PendingInput] = []
    var hasLargePaste: Bool { largePaste != nil }
    /// 上次发送给 tmux control client 的整体尺寸。
    private var lastClientSize: (UInt16, UInt16)?
    /// 已排队但尚未发送的整体尺寸；窗口 live resize 期间只保留最后一帧。
    private var pendingClientSize: (UInt16, UInt16)?
    private var clientResizeWorkItem: DispatchWorkItem?
    /// Herdr/shell 的 pane resize。分屏第一帧经常量到半高，立刻写回会把
    /// 下一格 Observe 锁在 12 行。短延迟只保留最后一格。
    private var coalescedPaneSizes: [UInt32: (UInt16, UInt16)] = [:]
    private var paneResizeWorkItems: [UInt32: DispatchWorkItem] = [:]
    private static let paneResizeCoalesce: TimeInterval = 0.08
    /// 同一 pane 待合并的增量输出：codex/agent 一帧会被拆成多个 PaneOutput
    /// 事件，分帧喂给 SwiftTerm 会让中间态把输入行逐帧推走（一直换行），
    /// 也造成高频重绘；合并后一次 feed 保持稳定。
    private var pendingFeeds = FairPaneFeedScheduler()
    private var feedFlushWorkItem: DispatchWorkItem?
    private static let feedFlushInterval: TimeInterval = FlatChrome.eventPollInterval
    /// One VT parse may exceed the pass budget, so keep each atomic feed small.
    private static let feedChunkBytes = 16 * 1024
    private static let feedTimeBudget: TimeInterval = 0.004
    /// A single pane may repaint faster than SwiftTerm can parse. Fence only
    /// that pane and request a fresh baseline before its queue grows without
    /// bound; other panes continue through the round-robin scheduler.
    private static let liveOutputCap = 2 * 1024 * 1024
    /// Surface seed 可能包含完整 scrollback；分块投喂，避免一次同步 feed
    /// 占住主线程，让 connect/Cmd-Shift-P 或 tab 切换出现 beachball。
    private struct PendingSeed {
        let view: MuxTerminalView
        let data: Data
        var offset: Int
        let scrollToLatest: Bool
    }
    private var pendingSeeds: [UInt32: PendingSeed] = [:]
    private var seedingPanes = Set<UInt32>()
    /// 后台 Workspace 关掉 viewCreation 时仍把快照留着，第一次建 Surface 立刻种。
    private var pendingSnapshots: [UInt32: Data] = [:]
    /// 隐藏 Workspace 关掉 viewCreation 时保留最新完整 frame；它必须在
    /// scene 可见后替换当前屏幕，不能降级成普通 output 追加。
    private var pendingFrames: [UInt32: Data] = [:]
    /// 快照之后、建 view 之前到达的 live 字节。有上限，避免后台 TUI 把内存撑爆。
    private var pendingBackgroundOutput: [UInt32: Data] = [:]
    private static let stashedOutputCap = 256 * 1024
    /// 后台 live 超过上限后，任意 suffix 已不再是可解析基线。该 pane 在
    /// Runtime 发来新 snapshot/full frame 前保持未就绪并丢弃后续增量。
    private var needsAuthoritativeSnapshot = Set<UInt32>()
    private var requestedAuthoritativeSnapshots = Set<UInt32>()
    /// 尚未完成过首屏的 pane：seed 期间 PaneLayout 隐藏 host。
    /// 已经显示过的 pane 再 seed 时保持可见，避免切 tab 闪白。
    private var surfaceReadyPanes = Set<UInt32>()
    private var seedFlushWorkItem: DispatchWorkItem?
    private static let seedChunkBytes = 32 * 1024
    private static let seedTimeBudget: TimeInterval = 0.004
    /// 同一 pane 的 resize 失败只报告一次，避免轮询/重绘时刷屏。
    private var reportedResizeFailures = Set<UInt32>()
    private var reportedClientResizeFailure = false

    /// SSH 流量统计：累计接收字节数 + 最近窗口速率（bytes/s）。
    /// 供 statusbar 的 SSH Traffic Monitor 显示实时下行速率。
    private(set) var totalBytesReceived: UInt64 = 0
    private var trafficTimestamps: [TimeInterval] = []
    private var trafficByteCounts: [UInt64] = []
    private var lastTrafficRate: UInt64 = 0
    /// 最近一次统计更新时间，用于周期刷新 statusbar 流量显示。
    private(set) var trafficRate: UInt64 = 0

    weak var focusTarget: MuxTerminalView?
    var onOutputSnippetChanged: ((String) -> Void)?
    /// MainWindow supplies the single UI-to-Core command boundary.  Terminal
    /// input and resize callbacks never call CoreBridge directly.
    var enqueueCoreCommand: ((QueuedMuxCommand) -> Bool)?
    /// 大段粘贴开始或结束。窗口用它开关底栏转圈。
    var onLargePasteActivityChanged: (() -> Void)?
    /// Surface 首帧完成后通知布局层一次性显示 PaneHostView。
    /// 回调只在主线程触发；后台 slot 不创建/重建 AppKit view。
    var onSurfaceReadinessChanged: ((UInt32, Bool) -> Void)?
    var onError: ((String) -> Void)?
    /// 图片粘贴开始编码。MainWindow 据此立刻显示反馈条，不必等 Core 上传开始。
    var onImagePasteEncoding: (() -> Void)?
    /// 图片粘贴在上传之前就失败（图片无效、已有粘贴在进行）。
    var onImagePasteFailed: ((String) -> Void)?
    /// 测试可替换；生产默认通过 CoreBridge 发 runtime-neutral snapshot task。
    var onAuthoritativeSnapshotRequired: ((UInt32) -> Bool)?
    /// viewport 变化（滚轮 / 回底）：窗口用来显示跳转最新按钮。
    var onViewportChanged: ((UInt32, UInt32) -> Void)?
    /// 离开底部期间新增的行数变化；窗口用来显示 `↓ +N`。
    var onUnseenLinesChanged: ((UInt32, UInt32) -> Void)?

    private var unseenLines: [UInt32: UInt32] = [:]
    /// seed 尚未完成时收到的程序化 viewport 请求。首屏完成会默认回到底部，
    /// 但命令时间线/搜索可能在这段窗口内要求跳到历史；该请求必须在 seed
    /// 写完后重新应用，不能被 finishSeed 的默认 scrollToLatest 覆盖。
    private var pendingViewportOffsets: [UInt32: UInt32] = [:]
    /// attach 前历史。snapshot reset 后还要再 prepend 一次。
    private var savedHistory: [UInt32: [String]] = [:]
    private var pendingHistory: [UInt32: [String]] = [:]
    /// `applyViewport`/回底是程序主动改变 native scroll position，回调只做
    /// 重绘通知，不再把 native 的浮点位置反算回 core，避免搜索跳转漂移。
    private var applyingNativeScroll = Set<UInt32>()

    deinit {
        clientResizeWorkItem?.cancel()
        for item in paneResizeWorkItems.values {
            item.cancel()
        }
        seedFlushWorkItem?.cancel()
    }

    init(
        bridge: CoreBridge,
        workspaceID: String? = nil,
        runtimeID: String? = nil,
        targetConfig: TargetConfig? = nil,
        fontFamily: String = MuxtermTerminalFont.defaultFamily,
        fontSize: CGFloat = MuxtermTerminalFont.defaultSize,
        lineSpacing: CGFloat = MuxtermTerminalFont.defaultSpacing,
        columnSpacing: CGFloat = MuxtermTerminalFont.defaultSpacing
    ) {
        self.bridge = bridge
        self.workspaceID = workspaceID
        self.runtimeID = runtimeID
        self.connectionTarget = targetConfig
        self.fontFamily = fontFamily
        self.fontSize = MuxtermTerminalFont.clamp(fontSize)
        self.lineSpacing = MuxtermTerminalFont.clampSpacing(lineSpacing)
        self.columnSpacing = MuxtermTerminalFont.clampSpacing(columnSpacing)
    }

    /// Update the backend status for this scene without consulting the active bridge slot.
    func cacheBackendStatus(_ status: UInt32) {
        backendStatus = status
    }

    /// 连接面板切换 local / SSH session 后更新桥接对象。
    func updateBridge(_ bridge: CoreBridge, workspaceID: String? = nil) {
        self.bridge = bridge
        self.workspaceID = workspaceID
        backendStatus = WorkspaceBackendStatus.connected
        viewCreationEnabled = true
        bridgeQueriesEnabled = true
        for view in views.values {
            view.removeFromSuperview()
        }
        views.removeAll()
        expectedPaneSizes.removeAll()
        sourcePaneSizes.removeAll()
        swiftTermSeeded.removeAll()
        lastPtySize.removeAll()
        pendingPtySizes.removeAll()
        pendingInputs.removeAll()
        if largePaste != nil || !inputHeldForPaste.isEmpty {
            largePaste = nil
            inputHeldForPaste.removeAll()
            onLargePasteActivityChanged?()
        }
        lastClientSize = nil
        pendingClientSize = nil
        clientResizeWorkItem?.cancel()
        clientResizeWorkItem = nil
        coalescedPaneSizes.removeAll()
        for item in paneResizeWorkItems.values {
            item.cancel()
        }
        paneResizeWorkItems.removeAll()
        feedFlushWorkItem?.cancel()
        feedFlushWorkItem = nil
        pendingFeeds.removeAll()
        seedFlushWorkItem?.cancel()
        seedFlushWorkItem = nil
        pendingSeeds.removeAll()
        seedingPanes.removeAll()
        pendingSnapshots.removeAll()
        pendingFrames.removeAll()
        pendingBackgroundOutput.removeAll()
        needsAuthoritativeSnapshot.removeAll()
        requestedAuthoritativeSnapshots.removeAll()
        surfaceReadyPanes.removeAll()
        reportedResizeFailures.removeAll()
        reportedClientResizeFailure = false
        recentOutputSnippet = ""
        totalBytesReceived = 0
        trafficTimestamps.removeAll()
        trafficByteCounts.removeAll()
        trafficRate = 0
        unseenLines.removeAll()
        pendingViewportOffsets.removeAll()
        applyingNativeScroll.removeAll()
        onOutputSnippetChanged?(recentOutputSnippet)
    }

    private func execute(_ task: MuxTask) -> Int32 {
        guard let bridge else { return -1 }
        if let workspaceID {
            return bridge.execute(task: task, workspaceID: workspaceID)
        }
        return bridge.execute(task: task)
    }

    @discardableResult
    private func enqueueCoreOperation(
        _ operation: QueuedMuxOperation,
        failureMessage: String
    ) -> Bool {
        guard let enqueueCoreCommand else { return false }
        return enqueueCoreCommand(QueuedMuxCommand(
            workspaceID: workspaceID,
            operation: operation,
            failureMessage: failureMessage
        ))
    }

    private func setPaneViewport(paneId: UInt32, offset: UInt32) -> Int32 {
        guard let enqueueCoreCommand else { return -1 }
        let command = QueuedMuxCommand.viewport(
            workspaceID: workspaceID,
            paneID: paneId,
            offset: offset
        )
        return enqueueCoreCommand(command) ? 0 : -1
    }

    private func paneHistoryMaxOffset(paneId: UInt32, rows: UInt32) -> Int32 {
        guard let bridge else { return -1 }
        if let workspaceID {
            return bridge.paneHistoryMaxOffset(
                workspaceID: workspaceID,
                paneId: paneId,
                rows: rows
            )
        }
        return bridge.paneHistoryMaxOffset(paneId: paneId, rows: rows)
    }

    /// 后台 slot 使用：保留事件/索引消费，但禁止创建 AppKit view。
    /// 该开关只影响“懒建 Surface”，不影响已有 view 的清理或尺寸缓存。
    func setViewCreationEnabled(
        _ enabled: Bool,
        requestRecoverySnapshots: Bool = true
    ) {
        viewCreationEnabled = enabled
        if enabled && requestRecoverySnapshots {
            requestAuthoritativeSnapshotsIfNeeded()
        }
    }

    /// 暂停/恢复切 Workspace 期间的 bridge 查询。切换到缓存 Scene
    /// 时先复用本地 Surface；恢复后由下一轮正常 flush/geometry 任务补齐
    /// history capacity、viewport 和 tmux client resize。
    func setBridgeQueriesEnabled(_ enabled: Bool) {
        bridgeQueriesEnabled = enabled
        if !enabled {
            pendingClientSize = nil
            clientResizeWorkItem?.cancel()
            clientResizeWorkItem = nil
            for (paneId, size) in coalescedPaneSizes {
                pendingPtySizes[paneId] = size
            }
            coalescedPaneSizes.removeAll()
            for item in paneResizeWorkItems.values {
                item.cancel()
            }
            paneResizeWorkItems.removeAll()
            return
        }
        flushDeferredBridgeWork()
    }

    /// 恢复 bridge 后补交切换窗口内积累的轻量写入。该方法只在主线程
    /// 调用；远端权威拓扑已经在 utility 队列完成，不能把新的查询放回
    /// Workspace 点击栈。
    private func flushDeferredBridgeWork() {
        guard bridgeQueriesEnabled else { return }
        flushPendingPtySizes()
        flushPendingViewportOffsets()
        flushPendingInputs()
    }

    /// 后台 Surface 队列发现某个 pane 的增量基线已经不完整。
    ///
    /// 这里只登记缺口，不立即发 Runtime task。调用方可能还在同一批中
    /// 交付一个更新的 PaneSnapshot；等该批结束后再请求，避免无谓的重复
    /// snapshot 和前后两个 baseline 交错。
    func markNeedsAuthoritativeSnapshot(paneId: UInt32) {
        dispatchPrecondition(condition: .onQueue(.main))
        // 直接 PTY 没有可重放的完整帧；snapshot fence 会永久吞掉后续输出。
        guard !isDirectPtyTerminal else { return }
        needsAuthoritativeSnapshot.insert(paneId)
        requestedAuthoritativeSnapshots.remove(paneId)
    }

    private func requestAuthoritativeSnapshotsIfNeeded() {
        guard viewCreationEnabled, bridgeQueriesEnabled else { return }
        let panes = needsAuthoritativeSnapshot
            .subtracting(requestedAuthoritativeSnapshots)
            .sorted()
        for paneId in panes {
            let accepted: Bool
            if let callback = onAuthoritativeSnapshotRequired {
                accepted = callback(paneId)
            } else {
                accepted = execute(.requestPaneSnapshot(paneId)) == 0
            }
            if accepted {
                requestedAuthoritativeSnapshots.insert(paneId)
            } else {
                // direct PTY 等无法重建 Surface 的 Runtime：只允许回退到
                // 已缓存的安全 baseline，溢出的 suffix 已经永久丢弃。
                needsAuthoritativeSnapshot.remove(paneId)
                requestedAuthoritativeSnapshots.remove(paneId)
            }
        }
    }

    /// attach 已经把这个 client 尺寸发给 tmux 时，切 tab 不要再 refresh-client -C。
    func noteClientSize(_ size: (UInt16, UInt16)) {
        lastClientSize = size
    }

    /// 判断 pane 是否已经有可复用的 Surface。隐藏 Workspace 只喂已有 view。
    func hasView(for paneId: UInt32) -> Bool {
        views[paneId] != nil
    }

    /// 判断某 pane 的 Surface 是否已经可以安全显示。
    /// 从未完成过首屏的 pane 保持隐藏；已经显示过的 pane 再收到 snapshot
    /// 时继续可见，避免切 tab 先有画面再白屏。
    func isSurfaceReady(for paneId: UInt32) -> Bool {
        surfaceReadyPanes.contains(paneId)
    }

    private func setSurfaceReady(_ paneId: UInt32, _ ready: Bool) {
        let changed: Bool
        if ready {
            changed = surfaceReadyPanes.insert(paneId).inserted
        } else {
            changed = surfaceReadyPanes.remove(paneId) != nil
        }
        guard changed else { return }
        onSurfaceReadinessChanged?(paneId, ready)
    }

    /// 将一次 Surface seed 放入主线程分块调度器。
    /// 尚未显示过的 pane 先藏起来；已经在画的 pane 就地 reset，不要闪白。
    private func enqueueSeed(
        paneId: UInt32,
        view: MuxTerminalView,
        data: Data,
        scrollToLatest: Bool
    ) {
        if !surfaceReadyPanes.contains(paneId) {
            setSurfaceReady(paneId, false)
        }
        pendingSeeds[paneId] = PendingSeed(
            view: view,
            data: data,
            offset: 0,
            scrollToLatest: scrollToLatest
        )
        seedingPanes.insert(paneId)
        scheduleSeedFlush()
    }

    private func scheduleSeedFlush() {
        guard seedFlushWorkItem == nil, !pendingSeeds.isEmpty else { return }
        let work = DispatchWorkItem { [weak self] in
            self?.seedFlushWorkItem = nil
            self?.flushPendingSeeds()
        }
        seedFlushWorkItem = work
        DispatchQueue.main.async(execute: work)
    }

    /// 标记一个 seed 已完整写入 SwiftTerm。ready 通知延迟到同一轮的 live
    /// catch-up 完成后，避免 host 在快照和增量之间短暂暴露半帧。
    private func finishSeed(
        paneId: UInt32,
        seed: PendingSeed,
        completed: inout Set<UInt32>
    ) {
        pendingSeeds.removeValue(forKey: paneId)
        seedingPanes.remove(paneId)
        swiftTermSeeded.insert(paneId)
        if let lines = pendingHistory.removeValue(forKey: paneId) ?? savedHistory[paneId] {
            seed.view.prependHistoryLines(lines)
        }
        if let requestedOffset = pendingViewportOffsets.removeValue(forKey: paneId) {
            // 首屏 feed 完成后再应用 seed 期间排队的显式历史请求；此时
            // SwiftTerm 已经拥有完整 scrollback，offset 才有真实几何意义。
            if bridgeQueriesEnabled {
                applyViewportToSurface(
                    paneId: paneId,
                    view: seed.view,
                    offset: requestedOffset
                )
            } else {
                pendingViewportOffsets[paneId] = requestedOffset
            }
        } else if seed.scrollToLatest {
            applyingNativeScroll.insert(paneId)
            seed.view.scrollToLatest()
            applyingNativeScroll.remove(paneId)
            if bridgeQueriesEnabled {
                _ = setPaneViewport(paneId: paneId, offset: 0)
            } else {
                pendingViewportOffsets[paneId] = 0
            }
        }
        completed.insert(paneId)
    }

    /// 每次只处理有限字节/时间，把 run loop 让给 AppKit 的输入和 tab 事件。
    private func flushPendingSeeds() {
        let started = ProcessInfo.processInfo.systemUptime
        var completed = Set<UInt32>()
        while let paneId = pendingSeeds.keys.first {
            guard var seed = pendingSeeds[paneId] else { continue }
            let remaining = seed.data.count - seed.offset
            if remaining <= 0 {
                finishSeed(paneId: paneId, seed: seed, completed: &completed)
                continue
            }

            let end = min(seed.offset + Self.seedChunkBytes, seed.data.count)
            let chunk = Data(seed.data[seed.offset..<end])
            seed.view.feedOutput(chunk, isSnapshot: seed.offset == 0)
            seed.offset = end
            if seed.offset >= seed.data.count {
                finishSeed(paneId: paneId, seed: seed, completed: &completed)
            } else {
                pendingSeeds[paneId] = seed
            }

            if ProcessInfo.processInfo.systemUptime - started >= Self.seedTimeBudget {
                break
            }
        }
        if !pendingSeeds.isEmpty {
            scheduleSeedFlush()
        }
        if !pendingFeeds.isEmpty {
            // seed 完成后再交付其期间排队的 live `%output`。
            flushPendingFeeds()
        }
        // 只有 seed 和同一期间的 live catch-up 都完成后才显示 host。
        // 多 pane 可在各自 seed 完成的同一轮独立变为 ready。
        for paneId in completed where !pendingFeeds.contains(paneId) {
            setSurfaceReady(paneId, true)
        }
    }

    /// 当前字体的格子像素；自动切分用长边，不拿 cols/rows 硬比。
    func sharedCellSizeInPoints() -> (width: CGFloat, height: CGFloat)? {
        views.values.lazy.compactMap { $0.terminalCellSizeInPoints() }.first
    }

    /// 获取或创建指定 pane 的终端视图。
    ///
    /// 新建 Surface 保持空白，等 Runtime 的 `PaneSnapshot` / `PaneOutput`。
    /// 禁止从 Index 的 ANSI dump 播种。
    func view(for paneId: UInt32) -> MuxTerminalView {
        if let existing = views[paneId] {
            return existing
        }
        let view = MuxTerminalView(
            paneId: paneId,
            fontFamily: fontFamily,
            fontSize: fontSize,
            lineSpacing: lineSpacing,
            columnSpacing: columnSpacing
        )
        view.muxtermResizeGridWithView = LocalPaneGridPolicy.allowsViewGridResize(
            usesClientResize: usesClientResize
        )
        view.inputHandler = self
        if bridge?.runtimeSupports(runtimeID ?? "", capability: "ServerScroll") == true {
            view.onServerScrollAt = { [weak self] lines, column, row, modifiers in
                guard let self else { return }
                _ = self.enqueueCoreOperation(
                    .task(MuxTask.scrollPane(
                        paneId, lines: lines, column: column, row: row, modifiers: modifiers
                    )),
                    failureMessage: MuxtermI18n.shared.tr(.errorCommandFailed)
                )
            }
        }
        let imageWorkspaceID = workspaceID
        view.onImagePaste = { [weak self, weak view] png in
            guard let self, let view, self.views[paneId] === view else { return }
            _ = self.enqueueCoreCommand?(QueuedMuxCommand(
                workspaceID: imageWorkspaceID,
                operation: .imagePaste(paneID: paneId, png: png),
                failureMessage: MuxtermI18n.shared.tr(.imagePasteFailed)
            ))
        }
        view.onImagePasteError = { [weak self] message in
            guard let self else { return }
            if let onImagePasteFailed = self.onImagePasteFailed {
                onImagePasteFailed(message)
            } else {
                self.onError?(message)
            }
        }
        view.onImagePasteEncoding = { [weak self] in self?.onImagePasteEncoding?() }
        view.onLargePaste = { [weak self] payload in
            self?.beginLargePaste(paneID: paneId, payload: payload)
        }
        view.onScrollPositionChanged = { [weak self] paneId, position, atLatest in
            self?.handleNativeScroll(paneId: paneId, position: position, atLatest: atLatest)
        }
        // 非直接 PTY 终端模拟器（tmux 控制模式 / daemon 代理）下禁止把
        // SwiftTerm 解析 pane 输出时生成的查询应答回写 pane。
        view.suppressOutputDrivenResponses = !isDirectPtyTerminal
        views[paneId] = view
        view.applyPalette(MuxtermTerminalColors.activePalette)
        // 先按 pane 真实尺寸 resize 模型：codex/cursor 的 erase-up 重绘按
        // 实际列数生成，模型宽度不一致会折行导致输入行逐帧漂移。
        if let size = expectedPaneSizes[paneId], size.cols >= 2, size.rows >= 1 {
            view.setMinimumModelSize(cols: size.cols, rows: size.rows)
            view.getTerminal().resize(cols: size.cols, rows: size.rows)
        }
        if bridgeQueriesEnabled {
            syncHistoryCapacity(paneId: paneId, view: view)
        }
        applyStashedSurface(paneId: paneId, view: view)
        return view
    }

    /// 后台丢掉的快照 / live 在第一次建 Surface 时补上，不必再等 tmux。
    private func applyStashedSurface(paneId: UInt32, view: MuxTerminalView) {
        if needsAuthoritativeSnapshot.contains(paneId) {
            requestAuthoritativeSnapshotsIfNeeded()
            return
        }
        if let data = pendingSnapshots.removeValue(forKey: paneId) {
            enqueueSeed(paneId: paneId, view: view, data: data, scrollToLatest: true)
            if let extra = pendingBackgroundOutput.removeValue(forKey: paneId) {
                queueLiveOutput(paneId, data: extra)
            }
            return
        }
        if let data = pendingFrames.removeValue(forKey: paneId) {
            // 完整 frame 是当前屏幕 baseline，不是首屏 snapshot seed；保持
            // native scrollback，并把它放在已经缓存的 live 之前。
            view.feedFull(data)
            swiftTermSeeded.insert(paneId)
            setSurfaceReady(paneId, true)
            if let extra = pendingBackgroundOutput.removeValue(forKey: paneId) {
                queueLiveOutput(paneId, data: extra)
            }
            return
        }
        if let extra = pendingBackgroundOutput.removeValue(forKey: paneId) {
            swiftTermSeeded.insert(paneId)
            if let lines = savedHistory[paneId] {
                view.prependHistoryLines(lines)
            }
            queueLiveOutput(paneId, data: extra)
            setSurfaceReady(paneId, true)
            return
        }
        if let lines = savedHistory[paneId] {
            view.prependHistoryLines(lines)
        }
    }

    /// 可见 pane 的 seed 立刻跑完，不要排在其它 tab 后面。
    func flushSeedsNow(paneIds: Set<UInt32>) {
        dispatchPrecondition(condition: .onQueue(.main))
        seedFlushWorkItem?.cancel()
        seedFlushWorkItem = nil
        var completed = Set<UInt32>()
        for paneId in paneIds {
            guard var seed = pendingSeeds[paneId] else { continue }
            if seed.offset < seed.data.count {
                let chunk = Data(seed.data[seed.offset...])
                seed.view.feedOutput(chunk, isSnapshot: seed.offset == 0)
                seed.offset = seed.data.count
            }
            finishSeed(paneId: paneId, seed: seed, completed: &completed)
        }
        if !pendingSeeds.isEmpty {
            scheduleSeedFlush()
        }
        if !pendingFeeds.isEmpty {
            flushPendingFeeds()
        }
        for paneId in completed where !pendingFeeds.contains(paneId) {
            setSurfaceReady(paneId, true)
        }
    }

    /// 记录后端报告的 pane 尺寸，并把已有 Surface 的模型对齐到这个格子。
    func updatePaneSizes(_ panes: [Pane]) {
        // 快照只列当前 tab；其它 tab 的 Surface 仍在消费后台 frame。
        // 保留它们的源格子，直到 STATE_PANE_CLOSED 明确回收。
        for pane in panes {
            applyPaneGrid(paneId: pane.id, cols: Int(pane.cols), rows: Int(pane.rows))
        }
    }

    /// resize 是 VT 流中的有序边界：前面的字节仍属于旧网格。
    func handleResize(paneId: UInt32, cols: Int, rows: Int) {
        flushOutputBeforeResize(paneId: paneId)
        applyPaneGrid(paneId: paneId, cols: cols, rows: rows)
    }

    private func flushOutputBeforeResize(paneId: UInt32) {
        if pendingSeeds[paneId] != nil {
            flushSeedsNow(paneIds: [paneId])
        }
        if let view = views[paneId] {
            while let (_, data) = pendingFeeds.pop(
                maxBytes: Self.feedChunkBytes, accepting: { $0 == paneId }
            ) {
                view.feedOutput(data)
            }
        }
    }

    /// tmux `PANE_RESIZED`：隐藏 tab 的 Surface 也要缩小，不能等切过去再靠像素。
    func applyPaneGrid(paneId: UInt32, cols: Int, rows: Int) {
        guard let target = PaneGridSyncPolicy.modelSize(tmuxCols: cols, tmuxRows: rows) else {
            return
        }
        sourcePaneSizes[paneId] = target
        var nextCols = target.cols
        var nextRows = target.rows
        // Herdr snapshot 的 cols/rows 是 split 矩形，不是当前 widget 分配。
        // 已布局时不得把 grok pane 缩回旧 split；tmux 仍以权威格子为准。
        if !usesClientResize, let view = views[paneId], let allocated = view.allocatedGridSize() {
            let merged = RemainingPaneGridPolicy.mergedGrid(
                requestedCols: nextCols,
                requestedRows: nextRows,
                allocatedCols: allocated.cols,
                allocatedRows: allocated.rows
            )
            nextCols = merged.cols
            nextRows = merged.rows
        }
        expectedPaneSizes[paneId] = (nextCols, nextRows)
        guard let view = views[paneId] else { return }
        if view.renderedGridSize.cols != nextCols || view.renderedGridSize.rows != nextRows {
            // snapshot 刷新和有序 resize 事件必须使用同一个输出屏障。
            flushOutputBeforeResize(paneId: paneId)
        }
        view.applyGridSize(
            cols: nextCols,
            rows: nextRows,
            followTail: view.isAtLatest()
        )
        if RemainingPaneGridPolicy.shouldWriteBack(
            usesClientResize: usesClientResize,
            requestedCols: cols,
            requestedRows: rows,
            mergedCols: nextCols,
            mergedRows: nextRows
        ) {
            terminal(view, sizeChanged: nextCols, rows: nextRows)
        }
        if bridgeQueriesEnabled {
            syncHistoryCapacity(paneId: paneId, view: view)
        }
    }

    /// SwiftTerm 的 native scrollback 必须至少覆盖 core 当前可滚动窗口。
    /// `history_max_offset` 是“离底行数”，加上 pane 行数后可覆盖 core
    /// 可能保留的空尾行；输出继续增长时在 flush 前再次扩容。只扩不缩，
    /// 因此不会因为 core 快照暂时变短而破坏用户当前历史视口。
    private func syncHistoryCapacity(paneId: UInt32, view: MuxTerminalView) {
        guard bridgeQueriesEnabled, bridge != nil else { return }
        let rows = UInt32(max(1, expectedPaneSizes[paneId]?.rows ?? view.getTerminal().rows))
        let rawMax = paneHistoryMaxOffset(paneId: paneId, rows: rows)
        guard rawMax >= 0 else { return }
        let (sum, overflow) = Int(rawMax).addingReportingOverflow(Int(rows))
        let desired = overflow ? Int.max : sum
        view.ensureHistoryCapacity(atLeast: max(1, desired))
    }

    /// headless/未布局时 SwiftTerm 模型可能只有 0~1 行，喂字节会丢；
    /// 至少保证 80x24 的合法模型尺寸。
    private func ensureValidModelSize(_ view: MuxTerminalView) {
        let dims = view.getTerminal().getDims()
        if dims.cols < 2 || dims.rows < 2 {
            view.getTerminal().resize(cols: 80, rows: 24)
        }
    }

    private func queueLiveOutput(_ paneId: UInt32, data: Data) {
        dispatchPrecondition(condition: .onQueue(.main))
        if !isDirectPtyTerminal {
            let pending = pendingFeeds.pendingBytes(for: paneId)
            if data.count > Self.liveOutputCap - min(pending, Self.liveOutputCap) {
                if pendingFeeds.compactToLatestFullRedraw(
                    paneID: paneId,
                    incoming: data,
                    maxBytes: Self.liveOutputCap
                ) {
                    appendSnippet(data)
                    recordTraffic(bytes: data.count)
                    scheduleFeedFlush()
                    return
                } else {
                    pendingFeeds.remove(paneID: paneId)
                    markNeedsAuthoritativeSnapshot(paneId: paneId)
                    requestAuthoritativeSnapshotsIfNeeded()
                    return
                }
            }
        }
        pendingFeeds.append(paneID: paneId, data: data)
        appendSnippet(data)
        recordTraffic(bytes: data.count)
        scheduleFeedFlush()
    }

    private func appendStashedOutput(paneId: UInt32, data: Data) {
        guard !needsAuthoritativeSnapshot.contains(paneId) else { return }
        var buf = pendingBackgroundOutput[paneId] ?? Data()
        if data.count > Self.stashedOutputCap - min(buf.count, Self.stashedOutputCap) {
            // 不能从 CSI/OSC/DCS 中间截尾，也不能把一个不完整 suffix 当 live。
            // 丢掉整段缓存并要求 Runtime 发新的权威 baseline。
            pendingBackgroundOutput.removeValue(forKey: paneId)
            needsAuthoritativeSnapshot.insert(paneId)
            requestedAuthoritativeSnapshots.remove(paneId)
            return
        }
        buf.append(data)
        pendingBackgroundOutput[paneId] = buf
    }

    /// 处理 PaneOutput 增量。已有 Surface 继续 feed；禁止 Index dump。
    func handleOutput(paneId: UInt32, data: Data) {
        dispatchPrecondition(condition: .onQueue(.main))
        guard !data.isEmpty else { return }
        if needsAuthoritativeSnapshot.contains(paneId) {
            requestAuthoritativeSnapshotsIfNeeded()
            return
        }
        if views[paneId] == nil {
            guard viewCreationEnabled || isDirectPtyTerminal else {
                appendStashedOutput(paneId: paneId, data: data)
                return
            }
        }
        let existed = views[paneId] != nil
        let view = view(for: paneId)
        if seedingPanes.contains(paneId) {
            // seed 发出之后到达的 live 增量，等 seed 完成再按序补上。
            queueLiveOutput(paneId, data: data)
            return
        }
        ensureValidModelSize(view)
        if !swiftTermSeeded.contains(paneId) {
            // 第一批 PTY 就是增量，不要去 Index 拉 ANSI dump。
            swiftTermSeeded.insert(paneId)
            queueLiveOutput(paneId, data: data)
            setSurfaceReady(paneId, true)
            return
        }
        // 即使用户正在看历史也必须继续 feed。SwiftTerm 的 native VT 会在
        // `userScrolling` 状态下保持当前 yDisp，同时把新行留在 scrollback。
        if PaneOutputFeedPolicy.shouldFeedEvent(
            viewExistedBeforeEvent: existed,
            seedCoveredEvent: false
        ) {
            queueLiveOutput(paneId, data: data)
        }
    }

    /// Runtime 的完整 `PaneFrame`：替换当前可见屏幕，保留 native
    /// scrollback。它和 `PaneSnapshot` 的 reset/seed 语义不同，也不能把
    /// 后续 `PaneOutput` 丢掉。
    func handleFrame(paneId: UInt32, data: Data) {
        dispatchPrecondition(condition: .onQueue(.main))
        needsAuthoritativeSnapshot.remove(paneId)
        requestedAuthoritativeSnapshots.remove(paneId)
        if views[paneId] == nil {
            guard viewCreationEnabled else {
                // 该 frame 覆盖它之前缓存的增量；后续 output 会继续追加到
                // 这个 baseline 之后。
                pendingSnapshots.removeValue(forKey: paneId)
                pendingFrames[paneId] = data
                pendingBackgroundOutput.removeValue(forKey: paneId)
                return
            }
        }
        pendingFrames.removeValue(forKey: paneId)
        pendingSnapshots.removeValue(forKey: paneId)
        // full frame 覆盖已经排队但尚未送入 SwiftTerm 的旧 live 字节。
        pendingFeeds.remove(paneID: paneId)
        pendingSeeds.removeValue(forKey: paneId)
        seedingPanes.remove(paneId)

        let view = view(for: paneId)
        ensureValidModelSize(view)
        // 整帧按 Runtime 格子绝对定位。先把模型对齐，否则满行进度和
        // TUI 会画进旧的 80 列里，折行后只剩一块白。
        // Herdr/shell 的格子不能超过视图：否则最右侧字形画出 pane 边界。
        if let size = sourcePaneSizes[paneId], size.cols >= 2, size.rows >= 1 {
            let fitted = usesClientResize
                ? (cols: size.cols, rows: size.rows)
                : view.gridClampedToView(cols: size.cols, rows: size.rows)
            view.applyGridSize(cols: fitted.cols, rows: fitted.rows, followTail: true)
        }
        view.feedFull(data)
        swiftTermSeeded.insert(paneId)
        setSurfaceReady(paneId, true)
        appendSnippet(data)
        recordTraffic(bytes: data.count)
    }

    /// Runtime 的权威 `PaneSnapshot`：一次 seed / 错格恢复。不是 Index dump。
    func handleSnapshot(paneId: UInt32, data: Data) {
        dispatchPrecondition(condition: .onQueue(.main))
        needsAuthoritativeSnapshot.remove(paneId)
        requestedAuthoritativeSnapshots.remove(paneId)
        // snapshot 覆盖它之前的所有 live；按事件顺序，之后的 output 会重新追加。
        pendingBackgroundOutput.removeValue(forKey: paneId)
        if views[paneId] == nil {
            guard viewCreationEnabled else {
                // 新 snapshot 是比后台缓存 full frame 更新的权威 baseline；
                // 若不清掉旧 frame，首次建 Surface 时会留下错误的 frame 重放。
                pendingFrames.removeValue(forKey: paneId)
                pendingSnapshots[paneId] = data
                return
            }
        }
        pendingSnapshots.removeValue(forKey: paneId)
        pendingFrames.removeValue(forKey: paneId)
        let viewExisted = views[paneId] != nil
        pendingFeeds.remove(paneID: paneId)
        pendingSeeds.removeValue(forKey: paneId)
        seedingPanes.remove(paneId)
        let view = view(for: paneId)
        ensureValidModelSize(view)
        if viewExisted {
            // Snapshot is an authoritative visible-screen replacement, not a new
            // Surface. Keep native scrollback and the already-applied history seed.
            view.feedOutput(
                PaneSnapshotPaintPolicy.baseline(data: data, existingSurface: true),
                isSnapshot: false
            )
            swiftTermSeeded.insert(paneId)
            setSurfaceReady(paneId, true)
        } else if data.isEmpty {
            view.feedOutput(Data(), isSnapshot: true)
            swiftTermSeeded.insert(paneId)
            setSurfaceReady(paneId, true)
        } else {
            swiftTermSeeded.remove(paneId)
            enqueueSeed(paneId: paneId, view: view, data: data, scrollToLatest: true)
        }
        appendSnippet(data)
        recordTraffic(bytes: data.count)
    }

    /// Runtime 的按行历史：写入 native scrollback，禁止 reset。
    func handleHistory(paneId: UInt32, data: Data) {
        dispatchPrecondition(condition: .onQueue(.main))
        let lines = PaneHistorySeedPolicy.decode(data)
        guard !lines.isEmpty else { return }
        savedHistory[paneId] = lines
        if views[paneId] == nil {
            guard viewCreationEnabled else { return }
        }
        let view = view(for: paneId)
        if seedingPanes.contains(paneId) {
            pendingHistory[paneId] = lines
            return
        }
        view.prependHistoryLines(lines)
    }

    private func scheduleFeedFlush(immediate: Bool = false) {
        guard feedFlushWorkItem == nil else { return }
        let work = DispatchWorkItem { [weak self] in
            self?.feedFlushWorkItem = nil
            self?.flushPendingFeeds()
        }
        feedFlushWorkItem = work
        if immediate {
            // 每轮仍受 feedTimeBudget 和逐 Pane round-robin 约束；这里只移除
            // 积压期间额外的 16ms 空窗，让 Cursor/Pi 重绘不会持续追上上限。
            DispatchQueue.main.async(execute: work)
        } else {
            DispatchQueue.main.asyncAfter(
                deadline: .now() + Self.feedFlushInterval,
                execute: work
            )
        }
    }

    func testFlushFeeds() {
        flushPendingFeeds()
    }

    /// AppKit 回归测试：模拟 attach/deferred Surface seed，不依赖真实 tmux
    /// 输出时序。生产路径仍统一经过 `enqueueSeed`。
    func testQueueSurfaceSeed(
        paneId: UInt32,
        view: MuxTerminalView,
        data: Data,
        scrollToLatest: Bool = false
    ) {
        // 测试夹具直接提供 view；生产路径由 `view(for:)` 完成注册。
        views[paneId] = view
        enqueueSeed(
            paneId: paneId,
            view: view,
            data: data,
            scrollToLatest: scrollToLatest
        )
    }

    /// AppKit 回归测试：模拟 attach seed 期间到达的按行历史，不依赖真实 tmux。
    func testQueueSurfaceHistory(paneId: UInt32, lines: [String]) {
        savedHistory[paneId] = lines
        pendingHistory[paneId] = lines
    }

    func testQueueSurfaceLiveOutput(paneId: UInt32, data: Data) {
        queueLiveOutput(paneId, data: data)
    }

    func testFlushSurfaceSeeds() {
        seedFlushWorkItem?.cancel()
        seedFlushWorkItem = nil
        flushPendingSeeds()
    }

    private func flushPendingFeeds() {
        dispatchPrecondition(condition: .onQueue(.main))
        feedFlushWorkItem = nil
        let started = ProcessInfo.processInfo.systemUptime
        while let (paneId, data) = pendingFeeds.pop(
            maxBytes: Self.feedChunkBytes,
            accepting: { [views, seedingPanes, swiftTermSeeded] paneID in
                views[paneID] != nil
                    && !seedingPanes.contains(paneID)
                    && swiftTermSeeded.contains(paneID)
            }
        ) {
            let rows = expectedPaneSizes[paneId]?.rows ?? 24
            guard let view = views[paneId] else { continue }
            syncHistoryCapacity(paneId: paneId, view: view)
            let wasAtLatest = view.isAtLatest()
            if !wasAtLatest {
                let added = UInt32(data.reduce(into: 0) { count, byte in
                    if byte == 0x0a { count += 1 }
                })
                if added > 0 {
                    let current = unseenLines[paneId] ?? 0
                    unseenLines[paneId] = current.addingReportingOverflow(added).overflow
                        ? UInt32.max
                        : current + added
                    onUnseenLinesChanged?(paneId, unseenLines[paneId] ?? 0)
                }
            }
            view.feedOutput(PanePaintPolicy.live(data, visibleRows: rows))
            if wasAtLatest {
                view.scrollToLatest()
            }
            if ProcessInfo.processInfo.systemUptime - started >= Self.feedTimeBudget {
                break
            }
        }
        if !pendingFeeds.isEmpty {
            scheduleFeedFlush(immediate: true)
        }
    }

    /// 每轮 poll 事件处理前调用，标记批次边界。
    func beginEventBatch() {
        // FFI poll 只负责批量取数，不改变 Surface 事件的顺序语义。
    }

    /// 本轮 poll 事件处理完毕。
    func endEventBatch() {
        // 保留显式边界入口，供 EventPump 标记批次边界；当前无需批次状态。
    }

    /// 移除已关闭 pane 的视图（只在 STATE_PANE_CLOSED 时调用；
    /// 切 tab / 布局重建不得丢视图，否则 SwiftTerm 状态被清掉，
    /// 切回来重放被截断的累计输出会乱码 / 黑屏）。
    func removePane(_ paneId: UInt32) {
        pendingFeeds.remove(paneID: paneId)
        expectedPaneSizes.removeValue(forKey: paneId)
        sourcePaneSizes.removeValue(forKey: paneId)
        pendingViewportOffsets.removeValue(forKey: paneId)
        pendingPtySizes.removeValue(forKey: paneId)
        coalescedPaneSizes.removeValue(forKey: paneId)
        paneResizeWorkItems[paneId]?.cancel()
        paneResizeWorkItems.removeValue(forKey: paneId)
        pendingInputs.removeAll { $0.paneId == paneId }
        pendingSeeds.removeValue(forKey: paneId)
        seedingPanes.remove(paneId)
        pendingSnapshots.removeValue(forKey: paneId)
        pendingFrames.removeValue(forKey: paneId)
        pendingBackgroundOutput.removeValue(forKey: paneId)
        needsAuthoritativeSnapshot.remove(paneId)
        requestedAuthoritativeSnapshots.remove(paneId)
        surfaceReadyPanes.remove(paneId)
        savedHistory.removeValue(forKey: paneId)
        pendingHistory.removeValue(forKey: paneId)
        // Surface feed 只在主线程。后台 slot 把事件 hop 回来再 remove。
        views[paneId]?.removeFromSuperview()
        views.removeValue(forKey: paneId)
        swiftTermSeeded.remove(paneId)
        unseenLines.removeValue(forKey: paneId)
        applyingNativeScroll.remove(paneId)
        lastPtySize.removeValue(forKey: paneId)
    }

    /// 当前连接是否由 tmux 控制 client 管理尺寸。
    ///
    /// 问 Catalog `SharedClientResize`，不要看共享 handle 的 constructor
    /// `backendType`：产品句柄永远是 `local`，按它判断会永远不发
    /// `refresh-client -C`，attach seed 被推迟，画面全白。
    var supportsMultiTab: Bool {
        if let runtimeID {
            return bridge?.runtimeSupports(runtimeID, capability: "MultiTab") ?? false
        }
        return usesClientResize
    }

    var usesClientResize: Bool {
        if let runtimeID {
            return bridge?.runtimeSupports(runtimeID, capability: "SharedClientResize") ?? false
        }
        switch bridge?.backendType {
        case "tmux", "ssh", "tmux-ssh":
            return true
        default:
            return false
        }
    }

    /// 分隔条拖动要不要提交绝对轴向尺寸。
    ///
    /// 后端自己维护 split 树时必须写回（`SplitResize`）：只改前端比例的话，
    /// 切 tab 回来/下次布局刷新就变回原样。
    var usesSplitResize: Bool {
        guard let runtimeID else { return false }
        return bridge?.runtimeSupports(runtimeID, capability: "SplitResize") ?? false
    }

    var supportsPaneZoom: Bool {
        guard let runtimeID else { return false }
        return bridge?.runtimeSupports(runtimeID, capability: "PaneZoom") ?? false
    }

    /// 前端是否为 pane PTY 的直接终端模拟器。
    ///
    /// 仅 shell Runtime 是：SwiftTerm 就是该 PTY 的终端模拟器，查询应答写回
    /// pty 是正确行为。tmux / herdr 以及 daemon 代理都不是，解析器应答
    /// 必须丢弃，否则经 send-keys 注入会泄漏成 shell 字面命令。
    var isDirectPtyTerminal: Bool {
        if let runtimeID {
            return runtimeID == "shell"
        }
        return bridge?.backendType == "local"
    }

    /// 布局完成后：先更新各个 SwiftTerm 的本地渲染尺寸，再按后端类型同步尺寸。
    /// tmux 模式只发送一次整体 client resize，避免 pane resize 逐个触发布局反馈。
    func syncAllVisibleSizes(
        paneIds: Set<UInt32>,
        container: NSView? = nil,
        pinToAllocation: Bool = false,
        clientTreeChanged: Bool = false
    ) {
        let pin = LocalPaneGridPolicy.pinsAllocationOnWindowResize(
            pinToAllocation: pinToAllocation,
            usesClientResize: usesClientResize
        )
        // pane 的格子不可能超过窗口内容区：缓存树重新挂载时 host 可能还拿着
        // 上一棵树的像素，直接当格子写回 Runtime 会把 pane 模型撑到 host 外
        // （dogfood：210 列模型配 93 列 host，提示符只剩前半截）。
        // 这里用窗口内容区而不是 container：container 本身可能就是错的。
        let ceiling = container.flatMap { paneGridCeiling(container: $0) }
        for id in paneIds {
            guard let view = views[id] else { continue }
            view.layoutSubtreeIfNeeded()
            if pin {
                let notify = RemainingPaneGridPolicy.shouldNotifyRuntime(
                    usesClientResize: usesClientResize
                )
                if view.syncToAllocatedGrid(
                    notifyResize: notify,
                    pinToAllocation: true,
                    maxGrid: ceiling
                ) {
                    expectedPaneSizes[id] = view.renderedGridSize
                }
            } else {
                let exact = expectedPaneSizes[id].map { (cols: $0.cols, rows: $0.rows) }
                _ = view.syncSizeToPty(
                    notifyResize: !usesClientResize,
                    exactGrid: usesClientResize ? exact : nil
                )
            }
        }
        if bridgeQueriesEnabled, usesClientResize, let container {
            syncClientSize(
                container: container,
                paneIds: paneIds,
                treeChanged: clientTreeChanged
            )
        }
    }

    /// 乐观全屏切换后按真实 allocation 追上目标格子。
    ///
    /// tmux 的权威格子来自 layout，一般路径必须等 layout-change；按像素改模型
    /// 会和 pane 实际网格差一个分隔条，TUI 底栏会落到输入行。乐观全屏切换是
    /// 例外：host 已经由前端放大、tmux 的 layout-change 还没回来，此时
    /// allocation 就是该 pane 的目标格子，等事件会让全屏 pane 一直停在
    /// split 格子。
    func syncSurfaceToAllocatedSize(paneId: UInt32, afterOptimisticLayout: Bool = false) {
        guard SurfaceAllocationPolicy.usesAllocation(
            usesClientResize: usesClientResize,
            afterOptimisticLayout: afterOptimisticLayout
        ) else { return }
        guard let view = views[paneId] else { return }
        view.layoutSubtreeIfNeeded()
        let notify = RemainingPaneGridPolicy.shouldNotifyRuntime(
            usesClientResize: usesClientResize
        )
        if view.syncToAllocatedGrid(notifyResize: notify) {
            expectedPaneSizes[paneId] = view.renderedGridSize
            view.forceRedraw()
        }
    }

    /// 取任一可见终端的字符格 point 尺寸；同一窗口字体统一。
    /// `refresh-client -C` 必须用 point，不能用 backing pixel 再除 scale。
    func cellSizeInPoints(paneIds: Set<UInt32>) -> (width: CGFloat, height: CGFloat)? {
        paneIds.lazy.compactMap { self.views[$0]?.terminalCellSizeInPoints() }.first
    }

    /// 取任一可见终端的字符格 backing pixel 尺寸；同一窗口字体统一。
    func cellSizeInPixels(paneIds: Set<UInt32>) -> (width: Int, height: Int)? {
        paneIds.lazy.compactMap { self.views[$0]?.terminalCellSizeInPixels() }.first
    }

    /// 取任一可见终端的外观前景/背景 hex，用于 tmux `refresh-client -r`。
    func themeHexColors() -> (fg: String, bg: String)? {
        views.values.first?.themeHexColors()
    }

    private func syncClientSize(
        container: NSView,
        paneIds: Set<UInt32>,
        treeChanged: Bool = false
    ) {
        guard bridgeQueriesEnabled else { return }
        guard let size = clientGridSize(container: container, paneIds: paneIds) else {
            return
        }
        let changed = lastClientSize?.0 != size.0 || lastClientSize?.1 != size.1
        guard changed else { return }
        let isRetinaError = lastClientSize.map {
            ClientGridHysteresis.isRetinaDoubleCount(from: $0, to: size)
        } ?? false
        guard !isRetinaError else { return }
        guard TreeChangeClientResizePolicy.shouldSend(
            previous: lastClientSize,
            next: size,
            treeChanged: treeChanged
        ) else {
            return
        }
        guard pendingClientSize?.0 != size.0 || pendingClientSize?.1 != size.1 else { return }

        pendingClientSize = size
        clientResizeWorkItem?.cancel()
        let work = DispatchWorkItem { [weak self, weak container] in
            guard let self, let container else { return }
            self.pendingClientSize = nil
            self.clientResizeWorkItem = nil
            self.sendClientResize(
                container: container,
                paneIds: paneIds,
                treeChanged: treeChanged
            )
        }
        clientResizeWorkItem = work
        // live resize 每个像素都会触发 layout；延迟一个短帧，只把最终
        // 字符格尺寸写给 tmux，避免 refresh-client/layout-change 互相追赶。
        DispatchQueue.main.asyncAfter(deadline: .now() + 0.04, execute: work)
    }

    private func sendClientResize(
        container: NSView,
        paneIds: Set<UInt32>,
        treeChanged: Bool = false
    ) {
        guard bridgeQueriesEnabled else { return }
        guard let size = clientGridSize(container: container, paneIds: paneIds) else {
            return
        }
        let changed = lastClientSize?.0 != size.0 || lastClientSize?.1 != size.1
        guard changed else { return }
        let isRetinaError = lastClientSize.map {
            ClientGridHysteresis.isRetinaDoubleCount(from: $0, to: size)
        } ?? false
        guard !isRetinaError else { return }
        guard TreeChangeClientResizePolicy.shouldSend(
            previous: lastClientSize,
            next: size,
            treeChanged: treeChanged
        ) else {
            return
        }
        let failureMessage = MuxtermI18n.shared.tr(.errorResizeClient)
        if enqueueCoreOperation(
            .resize(.client(cols: size.0, rows: size.1)),
            failureMessage: failureMessage
        ) {
            lastClientSize = size
            reportedClientResizeFailure = false
        } else if !reportedClientResizeFailure {
            reportedClientResizeFailure = true
            onError?(failureMessage)
        }
    }

    private func clientGridSize(
        container: NSView,
        paneIds: Set<UInt32>
    ) -> (UInt16, UInt16)? {
        guard !paneIds.isEmpty else { return nil }
        // 缓存 tab/Workspace 的任意 terminal 可能正处于 detach/reattach，
        // 此时从 view 取到的 cellDimension 会随窗口 scale 生命周期波动。
        // client 是整个可见容器的尺寸，直接用统一配置字体计算最稳定，
        // 且与 attach 前 initialClientSize 使用同一像素取整规则。
        let scale = container.window?.backingScaleFactor
            ?? NSScreen.main?.backingScaleFactor
            ?? 1
        let contentSize = (container as? TerminalClientContentSizing)?.terminalClientContentSize
            ?? container.bounds.size
        // 容器可能被缓存树/侧栏动画短暂撑出窗口，也可能还挂着旧树的像素。
        // client 格子跟着错，Runtime 就会把 pane 排到可见区域外（模型比
        // host 宽，字被裁在右边）。可见终端区只能是窗口内容区里的一部分。
        let windowContentSize = container.window?.contentView?.bounds.size
        guard ClientGridFitPolicy.isPlausible(
            container: contentSize,
            windowContent: windowContentSize
        ) else {
            noteClientGridReject(container: contentSize, window: windowContentSize)
            return nil
        }
        let visibleSize = ClientGridFitPolicy.fittedSize(
            container: contentSize,
            windowContent: windowContentSize
        )
        if visibleSize != contentSize {
            // 真的夹到了：说明布局把容器撑出窗口。记一笔，否则修的是症状
            // 而不是原因；日志去重，避免布局抖动刷屏。
            noteClientGridClamp(container: contentSize, window: windowContentSize)
        }
        let grid = MuxTerminalGridMetrics.clientSize(
            bounds: visibleSize,
            family: fontFamily,
            size: fontSize,
            backingScale: scale,
            lineSpacing: lineSpacing,
            columnSpacing: columnSpacing
        )
        if Self.clientGridDebugEnabled {
            let cell = MuxTerminalGridMetrics.cellSizeInPoints(
                family: fontFamily,
                size: fontSize,
                backingScale: scale,
                lineSpacing: lineSpacing,
                columnSpacing: columnSpacing
            )
            CoreBridge.log(
                "clientGrid container=\(type(of: container)) bounds=\(container.bounds) "
                    + "content=\(contentSize) visible=\(visibleSize) "
                    + "windowContent=\(String(describing: windowContentSize)) "
                    + "window=\(String(describing: container.window?.frame)) "
                    + "font=\(fontFamily)@\(fontSize) line=\(lineSpacing) col=\(columnSpacing) "
                    + "cell=\(cell) scale=\(scale) grid=\(String(describing: grid))"
            )
        }
        return grid
    }

    private static let clientGridDebugEnabled =
        ProcessInfo.processInfo.environment["MUXTERM_DEBUG_CLIENT_GRID"] != nil

    /// 夹取去重：同一对尺寸只记一次。
    private func noteClientGridClamp(container: NSSize, window: NSSize?) {
        let key = "\(Int(container.width))x\(Int(container.height))/"
            + "\(Int(window?.width ?? -1))x\(Int(window?.height ?? -1))"
        guard key != lastClientGridClampKey else { return }
        lastClientGridClampKey = key
        CoreBridge.log(
            "client grid clamped: container=\(container) windowContent="
                + "\(String(describing: window))",
            level: "warn"
        )
    }

    private var lastClientGridClampKey: String?

    /// 不合理测量只记一次，避免布局抖动刷屏。
    private func noteClientGridReject(container: NSSize, window: NSSize?) {
        let key = "reject:\(Int(container.width))x\(Int(container.height))/"
            + "\(Int(window?.width ?? -1))x\(Int(window?.height ?? -1))"
        guard key != lastClientGridRejectKey else { return }
        lastClientGridRejectKey = key
        CoreBridge.log(
            "client grid rejected: container=\(container) windowContent="
                + "\(String(describing: window)) — 容器不属于当前窗口",
            level: "warn"
        )
    }

    private var lastClientGridRejectKey: String?

    /// 测试用：直接量一次 client 格子（含窗口内容区上界夹取）。
    func clientGridSizeForTesting(
        container: NSView,
        paneIds: Set<UInt32>
    ) -> (UInt16, UInt16)? {
        clientGridSize(container: container, paneIds: paneIds)
    }

    /// 窗口内容区能装下的格子：任何 pane 模型的上界。
    private func paneGridCeiling(container: NSView) -> (cols: UInt16, rows: UInt16)? {
        let contentSize = container.window?.contentView?.bounds.size ?? container.bounds.size
        return MuxTerminalGridMetrics.clientSize(
            bounds: contentSize,
            family: fontFamily,
            size: fontSize,
            backingScale: container.window?.backingScaleFactor
                ?? NSScreen.main?.backingScaleFactor
                ?? 1,
            lineSpacing: lineSpacing,
            columnSpacing: columnSpacing
        )
    }

    /// 提交鼠标拖动后的单轴 pane 尺寸；tmux 会把结果保存到其窗口 layout。
    @discardableResult
    func resizePaneAxis(paneId: UInt32, horizontal: Bool, size: UInt16) -> Int32 {
        guard bridgeQueriesEnabled, usesClientResize else { return -1 }
        let failureMessage = MuxtermI18n.shared.tr(
            .errorResizeDivider,
            arguments: ["id": "\(paneId)"]
        )
        guard enqueueCoreOperation(
            .resize(.paneAxis(paneID: paneId, horizontal: horizontal, size: size)),
            failureMessage: failureMessage
        ) else {
            onError?(failureMessage)
            return -1
        }
        return 0
    }

    /// 强制重绘（分割后 Metal/layer 偶发留黑）。
    func forceRedraw(paneIds: Set<UInt32>) {
        for id in paneIds {
            views[id]?.forceRedraw()
        }
    }

    /// 运行期切换主题：更新所有终端视图的默认色、光标、ANSI 16 色。
    func applyPalette(_ palette: MuxtermPalette) {
        for view in views.values {
            view.applyPalette(palette)
        }
    }

    /// 运行期切换主题：更新所有终端视图的默认前景/背景。
    func applyTheme(fgHex: String, bgHex: String) {
        for view in views.values {
            view.setThemeColors(fgHex: fgHex, bgHex: bgHex)
        }
    }

    /// 运行期调整所有终端视图的字体（Cmd +/- / Cmd 0），
    /// 并立即按新字符格重新同步 PTY / tmux client 尺寸。
    func setFont(
        family: String? = nil,
        size: CGFloat,
        lineSpacing: CGFloat? = nil,
        columnSpacing: CGFloat? = nil,
        container: NSView?
    ) {
        let nextFamily = family.flatMap { $0.isEmpty ? nil : $0 } ?? fontFamily
        let nextSize = MuxtermTerminalFont.clamp(size)
        let nextLine = lineSpacing.map(MuxtermTerminalFont.clampSpacing) ?? self.lineSpacing
        let nextColumn = columnSpacing.map(MuxtermTerminalFont.clampSpacing) ?? self.columnSpacing
        let changed = nextFamily != fontFamily
            || nextSize != fontSize
            || abs(nextLine - self.lineSpacing) > 0.001
            || abs(nextColumn - self.columnSpacing) > 0.001
        fontFamily = nextFamily
        fontSize = nextSize
        self.lineSpacing = nextLine
        self.columnSpacing = nextColumn
        guard changed else { return }
        for view in views.values {
            view.setFont(
                family: fontFamily,
                size: fontSize,
                lineSpacing: self.lineSpacing,
                columnSpacing: self.columnSpacing
            )
        }
        guard !views.isEmpty else { return }
        let ids = Set(views.keys)
        if usesClientResize, let container {
            // tmux/ssh：整体 client 尺寸变化由 syncClientSize 下发。
            syncClientSize(container: container, paneIds: ids)
        } else {
            // local：每个视图按新字符格重算行列并通知 PTY resize。
            for id in ids {
                views[id]?.syncSizeToPty(notifyResize: true)
            }
        }
        forceRedraw(paneIds: ids)
    }

    // MARK: - TerminalInputHandler

    func terminal(_ view: MuxTerminalView, send data: ArraySlice<UInt8>) {
        // 仅转发到 FFI；显示只走 pty 回显的 PaneOutput（修双写）。
        sendInput(paneId: view.paneId, data: Data(data))
    }

    /// 测试/无障碍路径模拟 native SwiftTerm 的滚轮；生产滚轮直接由
    /// `TerminalView.scrollWheel` 处理。这里绝不能再喂 PaneBuf dump。
    func scrollPaneHistory(paneId: UInt32, deltaLines: Int) {
        guard let view = views[paneId] else { return }
        view.scrollLines(deltaLines)
    }

    /// 把 core viewport 映射到 SwiftTerm 原生 scrollback。只改变 yDisp，
    /// 不 reset、不 feed snapshot，因此不会破坏 live VT 状态。
    func applyViewport(paneId: UInt32, offset: UInt32) {
        let view = view(for: paneId)
        // Core viewport 与 SwiftTerm 滚动解耦：seed 期间仍要把 offset 写回
        // FFI，否则命令时间线/last-seen 读到的仍是 0。
        if bridgeQueriesEnabled {
            _ = setPaneViewport(paneId: paneId, offset: offset)
        }
        if seedingPanes.contains(paneId) {
            pendingViewportOffsets[paneId] = offset
            onViewportChanged?(paneId, offset)
            return
        }
        guard bridgeQueriesEnabled else {
            pendingViewportOffsets[paneId] = offset
            onViewportChanged?(paneId, offset)
            return
        }
        pendingViewportOffsets.removeValue(forKey: paneId)
        applyViewportToSurface(paneId: paneId, view: view, offset: offset)
        if offset == 0 {
            unseenLines[paneId] = 0
            onUnseenLinesChanged?(paneId, 0)
        }
        onViewportChanged?(paneId, offset)
    }

    func scrollToLatest(paneId: UInt32) {
        if seedingPanes.contains(paneId) {
            pendingViewportOffsets[paneId] = 0
        } else if !bridgeQueriesEnabled {
            pendingViewportOffsets[paneId] = 0
        }
        applyingNativeScroll.insert(paneId)
        views[paneId]?.scrollToLatest()
        applyingNativeScroll.remove(paneId)
        unseenLines[paneId] = 0
        onUnseenLinesChanged?(paneId, 0)
        if bridgeQueriesEnabled {
            _ = setPaneViewport(paneId: paneId, offset: 0)
        }
        onViewportChanged?(paneId, 0)
    }

    func unseenLineCount(paneId: UInt32) -> UInt32 {
        unseenLines[paneId] ?? 0
    }

    private func handleNativeScroll(paneId: UInt32, position: Double, atLatest: Bool) {
        guard bridgeQueriesEnabled, !applyingNativeScroll.contains(paneId) else { return }
        let rows = UInt32(max(1, expectedPaneSizes[paneId]?.rows ?? 24))
        let rawMax = paneHistoryMaxOffset(paneId: paneId, rows: rows)
        let maxOffset = rawMax < 0 ? 0 : UInt32(rawMax)
        let clamped = min(max(position, 0), 1)
        // alternate screen / 无历史时 position=0，仍然在最新位置。
        let offset = atLatest || maxOffset == 0
            ? 0
            : UInt32((Double(maxOffset) * (1 - clamped)).rounded())
        _ = setPaneViewport(paneId: paneId, offset: offset)
        if offset == 0 {
            unseenLines[paneId] = 0
            onUnseenLinesChanged?(paneId, 0)
        }
        onViewportChanged?(paneId, offset)
    }

    /// 给窗口级快捷键监视器发送已经编码好的终端控制字节。
    func sendRawInput(to view: MuxTerminalView, byte: UInt8) {
        sendInput(paneId: view.paneId, data: Data([byte]), errorKey: .errorSendControl)
    }

    func terminal(_ view: MuxTerminalView, sizeChanged cols: Int, rows: Int) {
        guard cols >= 2, rows >= 1, cols < 10000, rows < 10000 else { return }
        // tmux pane 的真实尺寸由 refresh-client -C 和 tmux layout 决定；
        // 这里不能把每个 SwiftTerm view 的尺寸再写回 tmux。
        guard !usesClientResize else { return }
        let c = UInt16(cols)
        let r = UInt16(rows)
        let paneId = view.paneId
        if let prev = lastPtySize[paneId], prev.0 == c, prev.1 == r {
            paneResizeWorkItems[paneId]?.cancel()
            paneResizeWorkItems.removeValue(forKey: paneId)
            coalescedPaneSizes.removeValue(forKey: paneId)
            return
        }
        guard bridgeQueriesEnabled else {
            pendingPtySizes[paneId] = (c, r)
            return
        }
        let size = (c, r)
        coalescedPaneSizes[paneId] = size
        paneResizeWorkItems[paneId]?.cancel()
        let work = DispatchWorkItem { [weak self] in
            guard let self else { return }
            guard let pending = self.coalescedPaneSizes[paneId],
                  pending.0 == size.0, pending.1 == size.1 else { return }
            self.coalescedPaneSizes.removeValue(forKey: paneId)
            self.paneResizeWorkItems.removeValue(forKey: paneId)
            guard self.bridgeQueriesEnabled else {
                self.pendingPtySizes[paneId] = size
                return
            }
            if let sent = self.lastPtySize[paneId], sent.0 == size.0, sent.1 == size.1 {
                return
            }
            self.sendPtyResize(paneId: paneId, cols: size.0, rows: size.1)
        }
        paneResizeWorkItems[paneId] = work
        DispatchQueue.main.asyncAfter(deadline: .now() + Self.paneResizeCoalesce, execute: work)
    }

    private func sendPtyResize(paneId: UInt32, cols: UInt16, rows: UInt16) {
        lastPtySize[paneId] = (cols, rows)
        let failureMessage = MuxtermI18n.shared.tr(
            .errorResizePane,
            arguments: ["id": "\(paneId)"]
        )
        if !enqueueCoreOperation(
            .resize(.pane(paneID: paneId, cols: cols, rows: rows)),
            failureMessage: failureMessage
        ), reportedResizeFailures.insert(paneId).inserted {
            onError?(failureMessage)
        }
    }

    private func flushPendingPtySizes() {
        guard !pendingPtySizes.isEmpty else { return }
        let sizes = pendingPtySizes
        pendingPtySizes.removeAll()
        for (paneId, size) in sizes {
            sendPtyResize(paneId: paneId, cols: size.0, rows: size.1)
        }
    }

    private func applyViewportToSurface(
        paneId: UInt32,
        view: MuxTerminalView,
        offset: UInt32
    ) {
        guard bridgeQueriesEnabled else {
            pendingViewportOffsets[paneId] = offset
            return
        }
        let rows = UInt32(max(1, expectedPaneSizes[paneId]?.rows ?? view.getTerminal().rows))
        syncHistoryCapacity(paneId: paneId, view: view)
        let rawMax = paneHistoryMaxOffset(paneId: paneId, rows: rows)
        let maxOffset = rawMax < 0 ? 0 : UInt32(rawMax)
        _ = setPaneViewport(paneId: paneId, offset: offset)
        applyingNativeScroll.insert(paneId)
        view.scrollToHistoryOffset(offset, maxOffset: maxOffset)
        applyingNativeScroll.remove(paneId)
    }

    private func flushPendingViewportOffsets() {
        guard bridgeQueriesEnabled, !pendingViewportOffsets.isEmpty else { return }
        let offsets = pendingViewportOffsets
        pendingViewportOffsets.removeAll()
        for (paneId, offset) in offsets {
            guard let view = views[paneId] else {
                pendingViewportOffsets[paneId] = offset
                continue
            }
            applyViewportToSurface(paneId: paneId, view: view, offset: offset)
            if offset == 0 {
                unseenLines[paneId] = 0
                onUnseenLinesChanged?(paneId, 0)
            }
            onViewportChanged?(paneId, offset)
        }
    }

    /// 把超过单次控制命令的粘贴切成几批。每一批仍写回发起时的 pane。
    func beginLargePaste(paneID: UInt32, payload: Data) {
        guard largePaste == nil else {
            onError?(MuxtermI18n.shared.tr(.textPasteBusy))
            return
        }
        let chunks = LargePastePlan.chunks(of: payload)
        guard !chunks.isEmpty else { return }
        if !LargePastePlan.needsProgress(byteCount: payload.count) {
            sendInput(paneId: paneID, data: payload)
            return
        }
        largePaste = LargePaste(paneID: paneID, chunks: chunks)
        onLargePasteActivityChanged?()
    }

    /// 本轮最多写出 `bytesPerTurn`。桥还停着时留在队列里，不改目标。
    func drainLargePaste() {
        guard bridgeQueriesEnabled, var job = largePaste else { return }
        var budget = LargePastePlan.bytesPerTurn
        while job.next < job.chunks.count, budget > 0 {
            let chunk = job.chunks[job.next]
            guard enqueuePasteChunk(paneID: job.paneID, data: chunk) else {
                finishLargePaste()
                return
            }
            budget -= chunk.count
            job.next += 1
        }
        if job.next >= job.chunks.count {
            finishLargePaste()
        } else {
            largePaste = job
        }
    }

    /// 粘贴结束或写失败后，把同一 pane 上暂存的按键按原顺序补上。
    private func finishLargePaste() {
        largePaste = nil
        let held = inputHeldForPaste
        inputHeldForPaste.removeAll()
        onLargePasteActivityChanged?()
        for input in held {
            sendInput(paneId: input.paneId, data: input.data, errorKey: input.errorKey)
        }
    }

    private func enqueuePasteChunk(paneID: UInt32, data: Data) -> Bool {
        let failureMessage = MuxtermI18n.shared.tr(
            .errorSendInput,
            arguments: ["id": "\(paneID)"]
        )
        guard enqueueCoreOperation(
            .input(paneID: paneID, data: data, quiet: false),
            failureMessage: failureMessage
        ) else {
            onError?(failureMessage)
            return false
        }
        return true
    }

    private func sendInput(
        paneId: UInt32,
        data: Data,
        errorKey: MuxtermTextKey = .errorSendInput
    ) {
        guard !data.isEmpty else { return }
        if TerminalInputEncoding.isUnexpectedSingleByte(data) {
            CoreBridge.log("dropped unexpected single-byte 0xff terminal input", level: "warning")
            return
        }
        if largePaste?.paneID == paneId {
            inputHeldForPaste.append(PendingInput(
                paneId: paneId,
                data: data,
                errorKey: errorKey
            ))
            return
        }
        guard bridgeQueriesEnabled else {
            pendingInputs.append(PendingInput(
                paneId: paneId,
                data: data,
                errorKey: errorKey
            ))
            return
        }
        let failureMessage = MuxtermI18n.shared.tr(
            errorKey,
            arguments: ["id": "\(paneId)"]
        )
        let operation: QueuedMuxOperation
        if data.count <= 64,
           TerminalMouseReportPolicy.isCoalescibleMotion(Array(data))
        {
            operation = .mouseMotion(paneID: paneId, data: data)
        } else {
            operation = .input(paneID: paneId, data: data, quiet: false)
        }
        if !enqueueCoreOperation(
            operation,
            failureMessage: failureMessage
        ) {
            onError?(failureMessage)
        }
    }

    private func flushPendingInputs() {
        guard !pendingInputs.isEmpty else { return }
        let inputs = pendingInputs
        pendingInputs.removeAll()
        for input in inputs {
            sendInput(
                paneId: input.paneId,
                data: input.data,
                errorKey: input.errorKey
            )
        }
    }

    private func appendSnippet(_ data: Data) {
        guard let text = String(data: data, encoding: .utf8), !text.isEmpty else { return }
        recentOutputSnippet += text
        if recentOutputSnippet.count > 400 {
            recentOutputSnippet = String(recentOutputSnippet.suffix(400))
        }
        onOutputSnippetChanged?(recentOutputSnippet)
    }

    /// 记录流量统计：在 2 秒滑动窗口内计算下行速率（bytes/s）。
    /// 供 statusbar 的 SSH Traffic Monitor 实时显示。
    func recordTraffic(bytes: Int) {
        guard bytes > 0 else { return }
        totalBytesReceived &+= UInt64(bytes)
        let now = Date().timeIntervalSince1970
        trafficTimestamps.append(now)
        trafficByteCounts.append(UInt64(bytes))
        // 淘汰 2 秒窗口外的样本
        let cutoff = now - 2.0
        while !trafficTimestamps.isEmpty, trafficTimestamps[0] < cutoff {
            trafficTimestamps.removeFirst()
            trafficByteCounts.removeFirst()
        }
        let windowBytes = trafficByteCounts.reduce(0, &+)
        trafficRate = windowBytes / 2
    }

    /// SSH 连接状态摘要（供 statusbar 显示）。
    /// 返回 backend 类型 + alias/session + 连接状态。
    var connectionSummary: (type: String, host: String?, status: String) {
        let type: String
        let host: String?
        if let connectionTarget {
            switch connectionTarget.transport {
            case .ssh(let name):
                type = "ssh"
                host = name
            case .local:
                type = "local"
                host = nil
            }
        } else {
            let idParts = workspaceID?.split(
                separator: "/", maxSplits: 4, omittingEmptySubsequences: false
            )
            let isSSH = idParts?.first.map(String.init) == "ssh"
                || (idParts == nil && bridge?.sshAlias != nil)
            type = isSSH ? "ssh" : "local"
            host = isSSH
                ? (idParts?.dropFirst().first.map(String.init) ?? bridge?.sshAlias)
                : nil
        }
        return (type, host, WorkspaceBackendStatus.label(backendStatus))
    }

    /// Workspace-scoped transport counters and detected application ports.
    func workspaceTrafficBytes() -> (down: UInt64, up: UInt64) {
        guard let bridge, let workspaceID else { return (totalBytesReceived, 0) }
        return bridge.workspaceTrafficBytes(workspaceID: workspaceID)
    }

    func workspaceSSHPorts() -> CoreSSHPortListing {
        guard connectionSummary.type == "ssh", let bridge, let workspaceID else {
            return CoreSSHPortListing(ports: [], scanPending: false, scanError: nil)
        }
        return bridge.workspaceSSHPorts(workspaceID: workspaceID)
    }

    @discardableResult
    func forwardSSHPort(_ remotePort: UInt16, allowLAN: Bool = false) -> Bool {
        guard connectionSummary.type == "ssh", let bridge, let workspaceID else { return false }
        do {
            try bridge.forwardSSHPort(workspaceID: workspaceID, remotePort: remotePort, allowLAN: allowLAN)
            return true
        } catch {
            onError?(error.localizedDescription)
            return false
        }
    }

    @discardableResult
    func ignoreSSHPort(_ remotePort: UInt16) -> Bool {
        guard let bridge, let workspaceID else { return false }
        return bridge.ignoreSSHPort(workspaceID: workspaceID, remotePort: remotePort) == 1
    }

    @discardableResult
    func stopSSHPort(_ remotePort: UInt16) -> Bool {
        guard let bridge, let workspaceID else { return false }
        return bridge.stopSSHPort(workspaceID: workspaceID, remotePort: remotePort) == 1
    }
}
