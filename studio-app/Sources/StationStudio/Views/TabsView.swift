import SwiftUI
import AppKit
import StationCore

struct TabsView: View {
    @ObservedObject var store: StationStore
    @Binding var pane: Pane
    @State private var address = ""
    @State private var openInBackground = true
    @State private var searchQuery = ""

    private let quickBookmarks: [(String, String, String)] = [
        ("LinkedIn Jobs", "https://www.linkedin.com/jobs", "briefcase"),
        ("Avito Rent", "https://www.avito.ma", "house"),
        ("GitHub", "https://github.com", "chevron.left.forwardslash.chevron.right"),
        ("Gemini", "https://gemini.google.com/app", "sparkles"),
    ]

    private var leasesByTarget: [String: LeaseDTO] {
        Dictionary(uniqueKeysWithValues: store.leases.map { ($0.targetId, $0) })
    }

    private var filteredPages: [ChromeTargetDTO] {
        let pages = store.tabs.filter { $0.type == "page" }
        let q = searchQuery.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !q.isEmpty else { return pages }
        return pages.filter {
            $0.title.localizedCaseInsensitiveContains(q) || $0.url.localizedCaseInsensitiveContains(q)
        }
    }

    private var agentLeasedPages: [ChromeTargetDTO] {
        let map = leasesByTarget
        return filteredPages.filter { map[$0.id] != nil }
    }

    private var humanPages: [ChromeTargetDTO] {
        let map = leasesByTarget
        return filteredPages.filter { map[$0.id] == nil }
    }

    var body: some View {
        if store.connectionStatus == .offline {
            OfflineView(store: store)
        } else {
            VStack(spacing: 0) {
                headerControls
                Divider()
                fleetMeshStrip
                Divider()

                if let notice = store.cockpitNotice, !notice.isEmpty {
                    HStack(spacing: 8) {
                        Image(systemName: "bolt.shield.fill")
                            .foregroundStyle(.cyan)
                        Text(notice)
                            .font(.caption)
                        Spacer()
                    }
                    .padding(.horizontal, 14)
                    .padding(.vertical, 6)
                    .background(Color.cyan.opacity(0.08))
                    Divider()
                }

                if filteredPages.isEmpty {
                    ContentUnavailableView(
                        searchQuery.isEmpty ? "No open tabs" : "No matching tabs",
                        systemImage: "macwindow",
                        description: Text("Pages open in Station's Chrome profile appear here.")
                    )
                } else {
                    List {
                        if !agentLeasedPages.isEmpty {
                            Section("Agent-Leased Tabs (Quarantined · \(agentLeasedPages.count))") {
                                ForEach(agentLeasedPages) { tab in
                                    row(tab, lease: leasesByTarget[tab.id])
                                }
                            }
                        }
                        Section("Human Focus Tabs (\(humanPages.count))") {
                            ForEach(humanPages) { tab in
                                row(tab, lease: nil)
                            }
                        }
                    }
                    .listStyle(.inset)
                }
            }
            .task {
                await store.refreshCockpitV3()
            }
        }
    }

    private var headerControls: some View {
        VStack(alignment: .leading, spacing: 10) {
            HStack(spacing: 8) {
                TextField("Enter URL to open in Chrome…", text: $address)
                    .textFieldStyle(.roundedBorder)
                    .onSubmit { open(address) }

                Toggle("Background", isOn: $openInBackground)
                    .toggleStyle(.checkbox)
                    .help("Open without stealing focus from your active window")

                Button("Open Tab") { open(address) }
                    .buttonStyle(.borderedProminent)
                    .disabled(address.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)

                Button {
                    Task { await store.sweepBloatedTabs() }
                } label: {
                    Label("Sweep RAM", systemImage: "memorychip")
                }
                .help("Recycle agent tabs exceeding 250 MB JS heap with zero cookie loss")

                if let activeBaton = agentLeasedPages.first(where: { $0.id == store.pinnedTargetId }) ?? agentLeasedPages.first {
                    let isHuman = store.batonHumanTargetId == activeBaton.id
                    Button(isHuman ? "Hand Back (⌘⇧B)" : "Take Over (⌘⇧B)") {
                        Task {
                            if isHuman {
                                await store.handBackBaton(targetId: activeBaton.id)
                            } else {
                                await store.takeOverBaton(targetId: activeBaton.id)
                            }
                        }
                    }
                    .keyboardShortcut("b", modifiers: [.command, .shift])
                    .help("Single non-colliding window-level Baton Pass shortcut (S-13)")
                }
            }

            HStack(spacing: 6) {
                Text("Personas:")
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(.secondary)
                ForEach(PersonaWorkspacePreset.defaults) { preset in
                    Button {
                        Task { await store.launchPersonaWorkspace(preset) }
                    } label: {
                        Label(preset.name, systemImage: preset.icon)
                            .font(.caption)
                    }
                    .controlSize(.small)
                    .help(preset.socks5Port != nil
                          ? "Launch isolated --user-data-dir locked to 4G SOCKS5 :\(preset.socks5Port!)"
                          : "Launch isolated --user-data-dir on CDP :\(preset.cdpPort)")
                }

                Divider().frame(height: 14)

                ForEach(quickBookmarks, id: \.0) { item in
                    Button {
                        open(item.1)
                    } label: {
                        Label(item.0, systemImage: item.2).font(.caption)
                    }
                    .controlSize(.small)
                }
                Spacer()
                TextField("Filter tabs…", text: $searchQuery)
                    .textFieldStyle(.roundedBorder)
                    .frame(width: 150)
            }
        }
        .padding(14)
    }

    private var fleetMeshStrip: some View {
        HStack(spacing: 10) {
            Label("Station Mesh", systemImage: "iphone.radiowaves.left.and.right")
                .font(.caption.weight(.semibold))
                .foregroundStyle(.secondary)

            if store.meshNodes.isEmpty {
                Text("No fleet nodes discovered")
                    .font(.caption)
                    .foregroundStyle(.tertiary)
            } else {
                ForEach(store.meshNodes) { node in
                    HStack(spacing: 6) {
                        Circle()
                            .fill(node.online ? Color.green : Color.orange)
                            .frame(width: 7, height: 7)
                        Text(node.nodeId)
                            .font(.caption.weight(.medium))
                        if let lat = node.latencyMs {
                            Text("\(Int(lat))ms")
                                .font(.caption2)
                                .foregroundStyle(.secondary)
                        }
                        if let mem = node.memAvailMb {
                            Text("\(mem)MB free")
                                .font(.caption2)
                                .foregroundStyle(.secondary)
                        }
                        if let t = node.batteryTempC {
                            Text(String(format: "%.1f°C", t))
                                .font(.caption2)
                                .foregroundStyle(t >= 39.0 ? .red : .secondary)
                        }
                        if node.browserPaused {
                            badge("PAUSED", color: .orange)
                        }
                    }
                    .padding(.horizontal, 8)
                    .padding(.vertical, 3)
                    .background(Color.secondary.opacity(0.08), in: Capsule())
                }
            }
            Spacer()
            Button {
                Task { await store.refreshCockpitV3() }
            } label: {
                Image(systemName: "arrow.clockwise")
            }
            .buttonStyle(.borderless)
            .help("Refresh leases, V8 heap telemetry, and Fleet Mesh nodes")
        }
        .padding(.horizontal, 14)
        .padding(.vertical, 7)
    }

    private func row(_ tab: ChromeTargetDTO, lease: LeaseDTO?) -> some View {
        let isMain = !store.tabURL.isEmpty && tab.url == store.tabURL
        let isPinned = store.pinnedTargetId == tab.id
        let mem = store.tabMemoryById[tab.id]
        let isHumanBaton = store.batonHumanTargetId == tab.id

        return HStack(spacing: 10) {
            Image(systemName: lease != nil ? "cpu.fill" : (isPinned ? "pin.circle.fill" : "globe"))
                .foregroundStyle(lease?.tainted == true ? .red : (lease != nil ? .cyan : (isPinned ? Color.accentColor : .secondary)))

            VStack(alignment: .leading, spacing: 2) {
                HStack(spacing: 6) {
                    Text(tab.title.isEmpty ? "Untitled" : tab.title)
                        .font(.callout.weight(.medium))
                        .lineLimit(1)
                    if isMain { badge("Main", color: .accentColor) }
                    if isPinned { badge("Pinned", color: .purple) }
                    if let l = lease {
                        badge(l.agentId, color: .cyan)
                        badge(l.tabTier.uppercased(), color: l.tabTier == "agent_fast" ? .green : (l.tabTier == "frozen" ? .gray : .blue))
                        if l.tainted {
                            badge("TAINTED", color: .red)
                        }
                    }
                    if let m = mem {
                        badge(String(format: "%.0f MB", m.jsHeapMb), color: m.overLimit ? .red : .secondary)
                    }
                }
                Text(tab.url)
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .lineLimit(1)
                    .truncationMode(.middle)
            }

            Spacer(minLength: 10)

            if let l = lease, l.tainted {
                Button("Touch ID Reset") {
                    Task {
                        let auth = await BiometricHITL.authorize(reason: "Reset tainted Station lease on \(tab.title)")
                        if case .success(let actor) = auth {
                            await store.resetLeaseTaint(targetId: tab.id, actor: actor)
                        }
                    }
                }
                .controlSize(.small)
                .tint(.red)
            }

            if lease != nil {
                Button(isHumanBaton ? "Hand Back" : "Take Over") {
                    Task {
                        if isHumanBaton {
                            await store.handBackBaton(targetId: tab.id)
                        } else {
                            await store.takeOverBaton(targetId: tab.id)
                        }
                    }
                }
                .controlSize(.small)
                .help("1-click Baton Pass between Human Focus and Agent-Fast execution")
            }

            Menu("Tier") {
                Button("Human (Full Render)") { Task { await store.setTabTier(targetId: tab.id, tier: "human") } }
                Button("Agent-Fast (Block Media/Fonts)") { Task { await store.setTabTier(targetId: tab.id, tier: "agent_fast") } }
                Button("Frozen (Zero CPU)") { Task { await store.setTabTier(targetId: tab.id, tier: "frozen") } }
            }
            .controlSize(.small)
            .frame(width: 64)

            Button("Inspect") {
                store.pinTab(tab.id)
                pane = .playground
                Task { await store.captureSnapshot() }
            }
            .controlSize(.small)

            Button("Focus") {
                Task { await store.activateTab(tab.id) }
            }
            .controlSize(.small)

            Button {
                Task { await store.closeTab(tab.id) }
            } label: {
                Label("Close", systemImage: "xmark").labelStyle(.iconOnly)
            }
            .controlSize(.small)
            .disabled(isMain)
        }
        .padding(.vertical, 3)
        .contextMenu {
            Button("Inspect in Workbench") {
                store.pinTab(tab.id)
                pane = .playground
                Task { await store.captureSnapshot() }
            }
            Button("Take Over Baton (Human)") { Task { await store.takeOverBaton(targetId: tab.id) } }
            Button("Hand Back Baton (Agent-Fast)") { Task { await store.handBackBaton(targetId: tab.id) } }
            Button("Copy URL") {
                NSPasteboard.general.clearContents()
                NSPasteboard.general.setString(tab.url, forType: .string)
            }
            Divider()
            Button("Close Tab", role: .destructive) { Task { await store.closeTab(tab.id) } }
                .disabled(isMain)
        }
    }

    private func badge(_ title: String, color: Color) -> some View {
        Text(title)
            .font(.caption2.weight(.semibold))
            .padding(.horizontal, 6)
            .padding(.vertical, 1)
            .foregroundStyle(color)
            .background(color.opacity(0.14), in: Capsule())
    }

    private func open(_ raw: String) {
        let text = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !text.isEmpty else { return }
        let url = text.contains("://") || text.hasPrefix("about:") ? text : "https://" + text
        address = ""
        Task { await store.openTab(url: url, background: openInBackground) }
    }
}
