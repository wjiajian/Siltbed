import { act, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, describe, expect, it, vi } from "vitest";
import { App } from "../App";
import type {
  AccessPolicyView,
  AppError,
  EmbeddingConsentPreviewView,
  EmbeddingProjectsView,
  ModelDownloadStatusView,
} from "../bindings";
import {
  analyzeEmbeddingRuntimeSync,
  expandSelectedProjectIds,
  formatBytes,
  formatDaemonReloadNotice,
  formatRevokeConsentNotice,
  isKeywordOnlyConfirmed,
  isOriginChanged,
  parseBaseUrlOrigin,
  summarizeAccessSection,
  summarizeEmbeddingSection,
  urlHasPortOrPath,
  validateRemoteFormLocal,
} from "../utils/settingsFormat";
import {
  createFakeTransport,
  makeAccessPolicy,
  makeConsentPreview,
  makeDaemonStatus,
  makeEmbeddingCatalog,
  makeEmbeddingProjects,
  makeEmbeddingStatus,
  makePresence,
  makeRemoteProfile,
  makeSourceStatus,
  makeSourcesView,
} from "./testHelpers";

function deferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (reason?: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

function appErr(kind: AppError["kind"], message: string, code: string | null = null): AppError {
  return { kind, message, code };
}

async function openSettingsSection(
  user: ReturnType<typeof userEvent.setup>,
  sectionLabel: RegExp | string,
) {
  const nav = await screen.findByRole("navigation", { name: "设置分区" });
  await user.click(within(nav).getByRole("button", { name: sectionLabel }));
}

afterEach(() => {
  vi.useRealTimers();
});

describe("D3 settings pure utilities", () => {
  it("detects scheme/host/port origin changes accurately without false positives on default ports or path changes", () => {
    expect(parseBaseUrlOrigin("https://api.example.com/v1")?.port).toBe(443);
    expect(parseBaseUrlOrigin("http://127.0.0.1:11434/v1")?.port).toBe(11434);
    expect(parseBaseUrlOrigin("https://user:pass@api.example.com/v1")).toBeNull();
    expect(parseBaseUrlOrigin("https://api.example.com/v1?key=1")).toBeNull();
    expect(parseBaseUrlOrigin("https://api.example.com/v1#frag")).toBeNull();

    // Same origin: path changed or explicit default port
    expect(isOriginChanged("https://api.example.com/v1", "https://api.example.com/v2")).toBe(false);
    expect(isOriginChanged("https://api.example.com/v1", "https://API.EXAMPLE.COM:443/v2")).toBe(
      false,
    );
    // Different origin: host, scheme, or port changed
    expect(isOriginChanged("https://api.example.com/v1", "https://other.example.com/v1")).toBe(
      true,
    );
    expect(isOriginChanged("https://api.example.com/v1", "http://api.example.com/v1")).toBe(true);
    expect(isOriginChanged("https://api.example.com/v1", "https://api.example.com:8443/v1")).toBe(
      true,
    );

    expect(urlHasPortOrPath("https://api.example.com")).toBe(false);
    expect(urlHasPortOrPath("https://api.example.com/")).toBe(false);
    expect(urlHasPortOrPath("https://api.example.com/v1")).toBe(true);
    expect(urlHasPortOrPath("https://api.example.com:8443")).toBe(true);
  });

  it("validates local remote form fields and requires a new key when host changes on a keyed profile", () => {
    const existing = makeRemoteProfile({
      base_url: "https://api.example.com/v1",
      key: "ready",
    });

    const missingFields = validateRemoteFormLocal(
      {
        profile: null,
        expectedSpecId: null,
        baseUrl: "",
        model: "",
        dimensions: "5000",
        minSimilarity: "1",
      },
      { existingRemote: null, hasKeyInput: false },
    );
    expect(missingFields.errors.base_url).toBeTruthy();
    expect(missingFields.errors.model).toBeTruthy();
    expect(missingFields.errors.dimensions).toMatch(/1 到 4096/);
    expect(missingFields.errors.min_similarity).toMatch(/0 到 1/);

    const hostChangedNoKey = validateRemoteFormLocal(
      {
        profile: existing.profile,
        expectedSpecId: existing.spec_id,
        baseUrl: "https://evil.example.net/v1",
        model: existing.model,
        dimensions: String(existing.dimensions),
        minSimilarity: String(existing.min_similarity),
      },
      { existingRemote: existing, hasKeyInput: false },
    );
    expect(hostChangedNoKey.errors.api_key).toMatch(/换了主机，请重新输入密钥/);

    const hostChangedWithKey = validateRemoteFormLocal(
      {
        profile: existing.profile,
        expectedSpecId: existing.spec_id,
        baseUrl: "https://evil.example.net/v1",
        model: existing.model,
        dimensions: String(existing.dimensions),
        minSimilarity: String(existing.min_similarity),
      },
      { existingRemote: existing, hasKeyInput: true },
    );
    expect(Object.keys(hostChangedWithKey.errors)).toHaveLength(0);
  });

  it("expands canonical projects with merged child IDs and formats Unchanged & revoke outcomes truthfully", () => {
    const projects = makeEmbeddingProjects().projects;
    expect(expandSelectedProjectIds(projects, ["proj-alpha", "proj-blocked"])).toEqual([
      "proj-alpha",
      "proj-alpha-old",
    ]);

    expect(formatDaemonReloadNotice("disable", "", "unchanged").message).toContain("没有重新加载");
    expect(formatDaemonReloadNotice("builtin", "qwen3", "unchanged").message).toContain(
      "没有重新加载",
    );
    const outdatedNotice = formatDaemonReloadNotice("remote", "api.example.com", "outdated");
    expect(outdatedNotice.severity).toBe("warning");
    expect(outdatedNotice.message).toContain("暂未确认新配置已生效");
    expect(outdatedNotice.message).toContain("请先更新 silt");

    const failedNotice = formatDaemonReloadNotice("disable", "", "failed");
    expect(failedNotice.severity).toBe("warning");
    expect(failedNotice.message).toContain("暂未确认新配置已生效");
    expect(failedNotice.message).toContain("请刷新核对");

    const revokeOutdated = formatRevokeConsentNotice({
      revoked: true,
      revision: 2,
      turned_off: true,
      daemon: "outdated",
      off_error: null,
    });
    expect(revokeOutdated.severity).toBe("warning");
    expect(revokeOutdated.message).toContain("暂未确认新配置已生效");
    expect(revokeOutdated.message).toContain("请先更新 silt");

    const revokeFailed = formatRevokeConsentNotice({
      revoked: true,
      revision: 2,
      turned_off: true,
      daemon: "failed",
      off_error: null,
    });
    expect(revokeFailed.severity).toBe("warning");
    expect(revokeFailed.message).toContain("暂未确认新配置已生效");
    expect(revokeFailed.message).toContain("请刷新核对");

    const revokeWithOffErr = formatRevokeConsentNotice({
      revoked: true,
      revision: 2,
      turned_off: false,
      daemon: null,
      off_error: appErr("daemon_error", "无法读取 config.toml", "config_unreadable"),
    });
    expect(revokeWithOffErr.severity).toBe("warning");
    expect(revokeWithOffErr.message).toContain("已撤销外发同意");
    expect(revokeWithOffErr.message).toContain("没能确认已停用");

    const revokeNotActive = formatRevokeConsentNotice({
      revoked: true,
      revision: 2,
      turned_off: false,
      daemon: null,
      off_error: null,
    });
    expect(revokeNotActive.severity).toBe("success");
    expect(revokeNotActive.message).toContain("未启用在线供应商");

    expect(formatBytes(488 * 1024 * 1024)).toBe("488 MB");
    expect(formatBytes(Math.round(1.2 * 1024 * 1024 * 1024))).toBe("1.2 GB");
  });

  it("analyzes config vs runtime sync truthfully across loading, unknown, mismatch, unreadable, and matched states", () => {
    const offCfg = makeEmbeddingCatalog({
      config: {
        state: "off",
        reason: null,
        reason_message: null,
        active_profile: null,
        active_model: null,
      },
      models: [],
      remotes: [],
    });
    const offStatus = makeEmbeddingStatus({
      state: { state: "off" },
      model: null,
      dimensions: null,
      remote: null,
    });
    const builtinStatus = makeEmbeddingStatus({
      state: { state: "idle" },
      model: "qwen3-embedding-0.6b",
      remote: null,
    });

    // Reloading -> loading (no false mismatch flash).
    expect(
      analyzeEmbeddingRuntimeSync({
        catalog: offCfg,
        status: builtinStatus,
        statusLoading: false,
        statusError: null,
        reloadingRuntime: true,
      }).kind,
    ).toBe("loading");

    // Failed status read -> status_unknown, keyword-only NOT confirmed.
    const statusErr = appErr("daemon_error", "读取失败");
    expect(
      analyzeEmbeddingRuntimeSync({
        catalog: offCfg,
        status: null,
        statusLoading: false,
        statusError: statusErr,
        reloadingRuntime: false,
      }).kind,
    ).toBe("status_unknown");
    expect(isKeywordOnlyConfirmed(offCfg, null, statusErr)).toBe(false);

    // Off config + running model -> mismatch with retry disable.
    const offMismatch = analyzeEmbeddingRuntimeSync({
      catalog: offCfg,
      status: builtinStatus,
      statusLoading: false,
      statusError: null,
      reloadingRuntime: false,
    });
    expect(offMismatch.kind).toBe("mismatch");
    if (offMismatch.kind === "mismatch") {
      expect(offMismatch.retryAction).toEqual({ kind: "disable" });
    }
    expect(isKeywordOnlyConfirmed(offCfg, builtinStatus, null)).toBe(false);

    // Builtin config + off runtime -> mismatch with retry use_builtin.
    const builtinCfg = makeEmbeddingCatalog();
    const builtinMismatch = analyzeEmbeddingRuntimeSync({
      catalog: builtinCfg,
      status: offStatus,
      statusLoading: false,
      statusError: null,
      reloadingRuntime: false,
    });
    expect(builtinMismatch.kind).toBe("mismatch");
    if (builtinMismatch.kind === "mismatch") {
      expect(builtinMismatch.retryAction).toEqual({
        kind: "use_builtin",
        model: "qwen3-embedding-0.6b",
      });
    }

    // Both off -> matched & confirmed keyword-only.
    expect(
      analyzeEmbeddingRuntimeSync({
        catalog: offCfg,
        status: offStatus,
        statusLoading: false,
        statusError: null,
        reloadingRuntime: false,
      }).kind,
    ).toBe("matched");
    expect(isKeywordOnlyConfirmed(offCfg, offStatus, null)).toBe(true);
  });
});

describe("D3 Settings UI (§18.1–§18.4)", () => {
  it("§18.1: renders 5 sections defaulting to Agent 访问, remembers last section across page switches, and reports read failures truthfully", async () => {
    const transport = createFakeTransport({
      sources: async () => {
        throw appErr("daemon_error", "读取来源失败");
      },
      embeddingStatus: async () => {
        throw appErr("daemon_error", "读取向量状态失败");
      },
    });
    const user = userEvent.setup();

    render(<App transport={transport} initialOptions={{ initialPage: "settings" }} />);

    const nav = await screen.findByRole("navigation", { name: "设置分区" });
    const accessBtn = within(nav).getByRole("button", { name: /Agent 访问/ });
    const sourcesBtn = within(nav).getByRole("button", { name: /对话来源/ });
    const searchBtn = within(nav).getByRole("button", { name: /语义搜索/ });
    const appearanceBtn = within(nav).getByRole("button", { name: /外观/ });
    const statusBtn = within(nav).getByRole("button", { name: /运行状态/ });

    expect(accessBtn).toHaveAttribute("aria-current", "true");
    expect(sourcesBtn).not.toHaveAttribute("aria-current");
    expect(searchBtn).toBeInTheDocument();
    expect(appearanceBtn).toBeInTheDocument();
    expect(statusBtn).toBeInTheDocument();

    // Failed sections truthfully show "没有读到" instead of normal status.
    await waitFor(() => {
      expect(sourcesBtn).toHaveTextContent("没有读到");
      expect(searchBtn).toHaveTextContent("没有读到");
    });

    // `silt embedding list` (embeddingCatalog) is NOT called before entering 语义搜索 (§18.3).
    expect(transport.embeddingCatalog).not.toHaveBeenCalled();

    // Switch to 对话来源, leave Settings to 待审, return -> 对话来源 is remembered.
    await user.click(sourcesBtn);
    expect(sourcesBtn).toHaveAttribute("aria-current", "true");
    const mainNav = screen.getByRole("navigation", { name: "主导航" });
    await user.click(within(mainNav).getByRole("button", { name: /待审/ }));
    await user.click(screen.getByRole("button", { name: "设置" }));

    const navAfter = await screen.findByRole("navigation", { name: "设置分区" });
    expect(within(navAfter).getByRole("button", { name: /对话来源/ })).toHaveAttribute(
      "aria-current",
      "true",
    );
  });

  it("§18.2 Agent 访问: renders capability matrix, arrow keys do not mutate, no optimistic flip on cancel, and enabling require_terminal masks other pages immediately", async () => {
    let policy: AccessPolicyView = makeAccessPolicy({
      agent_mode: "full",
      require_terminal: false,
    });
    const transport = createFakeTransport({
      accessPolicy: async () => policy,
      setAccessPolicy: async (input) => {
        if (input.agent_mode === "human_only") {
          throw appErr("presence_cancelled", "系统身份验证已取消");
        }
        policy = makeAccessPolicy({
          agent_mode: input.agent_mode ?? policy.agent_mode,
          require_terminal: input.require_terminal ?? policy.require_terminal,
        });
        return policy;
      },
    });
    const user = userEvent.setup();

    render(<App transport={transport} initialOptions={{ initialPage: "settings" }} />);

    await screen.findByRole("heading", { name: "Agent 访问" });
    expect(screen.getByText("提交新记忆，只进待审")).toBeInTheDocument();
    expect(screen.getByText(/挡不住能在本机运行命令/)).toBeInTheDocument();

    const tierGroup = screen.getByRole("group", { name: "Agent 权限档位" });
    const fullTierBtn = within(tierGroup).getByRole("button", { name: /可读可写/ });
    const writeOnlyBtn = within(tierGroup).getByRole("button", { name: /只能提交/ });
    const humanOnlyBtn = within(tierGroup).getByRole("button", { name: /仅人类可见/ });
    expect(fullTierBtn).toHaveAttribute("aria-pressed", "true");

    // Arrow keys on tier buttons do NOT change settings (§18.1).
    fullTierBtn.focus();
    fireEvent.keyDown(fullTierBtn, { key: "ArrowRight" });
    expect(transport.setAccessPolicy).not.toHaveBeenCalled();

    // Cancelled verification: no error toast, state stays unchanged (§18.3).
    await user.click(humanOnlyBtn);
    await waitFor(() => expect(transport.setAccessPolicy).toHaveBeenCalledTimes(1));
    expect(fullTierBtn).toHaveAttribute("aria-pressed", "true");
    expect(screen.queryByText(/取消/)).not.toBeInTheDocument();

    // Tighten to 只能提交 succeeds.
    await user.click(writeOnlyBtn);
    await waitFor(() => expect(writeOnlyBtn).toHaveAttribute("aria-pressed", "true"));

    // Turn ON "看正文前先验证" while unverified -> switching to 待审 immediately shows mask (§18.2).
    const gateSwitch = screen.getByRole("switch", { name: "看正文前先验证" });
    expect(gateSwitch).toHaveAttribute("aria-checked", "false");
    await user.click(gateSwitch);
    await waitFor(() => expect(gateSwitch).toHaveAttribute("aria-checked", "true"));

    const mainNav = screen.getByRole("navigation", { name: "主导航" });
    await user.click(within(mainNav).getByRole("button", { name: /待审/ }));
    expect(await screen.findByRole("button", { name: "验证后查看" })).toBeInTheDocument();
    expect(screen.queryByText("默认正文内容。")).not.toBeInTheDocument();
  });

  it("§18.2 对话来源: shows missing dir & errors, toggles with expected state, picks dir & resets default", async () => {
    let curSources = makeSourcesView({
      sources: [
        makeSourceStatus({
          provider: "claude_code",
          display_name: "Claude Code",
          enabled: false,
          root_dir: "/Volumes/Custom/claude",
          is_default_dir: false,
          dir_exists: false,
          sessions: 42,
          error_count: 3,
        }),
      ],
    });

    const transport = createFakeTransport({
      sources: async () => curSources,
      setSourceEnabled: async (input) => {
        const updated = { ...curSources.sources[0]!, enabled: input.enabled };
        curSources = { sources: [updated] };
        return updated;
      },
      pickAndSetSourceDir: async () => ({ outcome: "cancelled" as const }),
      resetSourceDir: async () => {
        const updated = {
          ...curSources.sources[0]!,
          root_dir: "/Users/example/.claude",
          is_default_dir: true,
          dir_exists: true,
        };
        curSources = { sources: [updated] };
        return updated;
      },
    });
    const user = userEvent.setup();

    render(<App transport={transport} initialOptions={{ initialPage: "settings" }} />);
    await openSettingsSection(user, /对话来源/);

    expect(await screen.findByText(/目录不存在/)).toBeInTheDocument();
    expect(screen.getByText(/已停止读取，旧对话仍然能搜/)).toBeInTheDocument();
    expect(screen.getByText(/3 个文件读取出错/)).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "恢复默认" })).toBeInTheDocument();

    // Cancelled directory picker does nothing silently.
    await user.click(screen.getByRole("button", { name: "改目录…" }));
    await waitFor(() => expect(transport.pickAndSetSourceDir).toHaveBeenCalledTimes(1));
    expect(transport.pickAndSetSourceDir).toHaveBeenCalledWith({
      provider: "claude_code",
      expected: {
        enabled: false,
        root_dir: "/Volumes/Custom/claude",
        is_default_dir: false,
      },
    });

    // Enable source -> toast explicitly mentions catching up missed conversations (§18.3).
    await user.click(screen.getByRole("switch", { name: "读取 Claude Code" }));
    expect(await screen.findByText(/正在补上停用期间的对话/)).toBeInTheDocument();

    // Reset default directory -> button disappears once is_default_dir becomes true.
    await user.click(screen.getByRole("button", { name: "恢复默认" }));
    await waitFor(() =>
      expect(screen.queryByRole("button", { name: "恢复默认" })).not.toBeInTheDocument(),
    );
  });

  it("§18.2/§18.3 语义搜索: unready model warns without RPC, download polls every 500ms, shows 正在核对 at 100%, allows nav during download, and reloads list on finish", async () => {
    let dlStatus: ModelDownloadStatusView = { state: "idle" };
    let catalog = makeEmbeddingCatalog({
      models: [
        {
          name: "qwen3-embedding-0.6b",
          dimensions: 1024,
          total_bytes: 1_288_490_188,
          downloaded_bytes: 1_288_490_188,
          state: "ready",
          in_use: true,
        },
        {
          name: "multilingual-e5-small",
          dimensions: 384,
          total_bytes: 500 * 1024 * 1024,
          downloaded_bytes: 100 * 1024 * 1024,
          state: "incomplete",
          in_use: false,
        },
      ],
    });

    const transport = createFakeTransport({
      embeddingCatalog: async () => catalog,
      embeddingStatus: async () =>
        makeEmbeddingStatus({
          state: {
            state: "paused",
            reason: "http_error",
            reason_message: "网络暂时不可用",
            retry_at_ms: Date.now() + 60_000,
          },
          pending_memories: 4,
          skipped_entities: 2,
        }),
      downloadStatus: async () => dlStatus,
      startModelDownload: async (input) => {
        dlStatus = {
          state: "downloading",
          model: input.model,
          downloaded_bytes: 250 * 1024 * 1024,
          total_bytes: 500 * 1024 * 1024,
        };
        return dlStatus;
      },
      disableEmbedding: async () => ({ daemon: "unchanged" as const }),
    });

    render(<App transport={transport} initialOptions={{ initialPage: "settings", initialSettingsSection: "search" }} />);

    expect(await screen.findByText(/multilingual-e5-small/)).toBeInTheDocument();
    expect(screen.getByText(/已暂停（网络暂时不可用/)).toBeInTheDocument();
    expect(screen.getByText(/跳过 2 条/)).toBeInTheDocument();

    // Clicking an unready model shows warning and does NOT call useBuiltinModel (§18.2).
    fireEvent.click(screen.getByRole("button", { name: /multilingual-e5-small/ }));
    expect(await screen.findByText(/要先下载这个模型/)).toBeInTheDocument();
    expect(transport.useBuiltinModel).not.toHaveBeenCalled();

    // `Unchanged` daemon reload is reported truthfully.
    fireEvent.click(screen.getByRole("button", { name: /只用关键词/ }));
    expect(await screen.findByText(/没有重新加载/)).toBeInTheDocument();

    // Start resume download -> downloadStatus polling runs every 500ms, nav stays enabled!
    vi.useFakeTimers({ shouldAdvanceTime: false });
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "继续下载" }));
      await Promise.resolve();
      await Promise.resolve();
    });

    expect(screen.getByRole("button", { name: "暂停" })).toBeInTheDocument();
    // Sidebar nav is NOT disabled during background download (§18.3).
    expect(screen.getByRole("button", { name: /待审/ })).toBeEnabled();

    // Bytes full but still downloading -> displays "正在核对" (§18.2).
    dlStatus = {
      state: "downloading",
      model: "multilingual-e5-small",
      downloaded_bytes: 500 * 1024 * 1024,
      total_bytes: 500 * 1024 * 1024,
    };
    await act(async () => {
      await vi.advanceTimersByTimeAsync(500);
    });
    expect(screen.getByText(/正在核对/)).toBeInTheDocument();

    // Download completes -> reloads embeddingCatalog (`silt embedding list`) automatically (§18.3).
    const catalogCallsBeforeDone = transport.embeddingCatalog.mock.calls.length;
    dlStatus = {
      state: "completed",
      model: "multilingual-e5-small",
      total_bytes: 500 * 1024 * 1024,
    };
    catalog = makeEmbeddingCatalog({
      models: catalog.models.map((m) =>
        m.name === "multilingual-e5-small"
          ? { ...m, state: "ready", downloaded_bytes: m.total_bytes }
          : m,
      ),
    });
    await act(async () => {
      await vi.advanceTimersByTimeAsync(500);
    });
    expect(transport.embeddingCatalog.mock.calls.length).toBeGreaterThan(catalogCallsBeforeDone);
    expect(screen.getByText(/已下载完成，核对无误/)).toBeInTheDocument();
  });

  it("§18.2–§18.4 online provider 3-step wizard: uncontrolled key cleared on failure, host-change key_required, unsaved draft preserved, merged IDs expanded, consent requires exact host, revoke splits off_error", async () => {
    const consoleSpy = vi.spyOn(console, "log").mockImplementation(() => {});
    const consoleErrSpy = vi.spyOn(console, "error").mockImplementation(() => {});

    let catalog = makeEmbeddingCatalog({
      remotes: [
        makeRemoteProfile({
          profile: "online",
          base_url: "https://api.example.com/v1",
          host: "api.example.com",
          model: "example-embed",
          key: "ready",
          consented: false,
          in_use: false,
        }),
      ],
      invalid_profiles: [
        {
          name: "bad-prof",
          reason: "insecure_base_url",
          reason_message: "非本机回环地址必须使用 https://。",
        },
      ],
    });

    let failSaveOnce = true;
    const previewDeferred = deferred<EmbeddingConsentPreviewView>();
    let useDeferredPreview = false;

    const transport = createFakeTransport({
      embeddingCatalog: async () => catalog,
      saveRemoteProvider: async (input) => {
        if (failSaveOnce) {
          failSaveOnce = false;
          throw appErr("invalid_request", "接口地址格式无效。", "invalid_base_url");
        }
        const saved = makeRemoteProfile({
          profile: input.profile ?? "online",
          base_url: input.base_url,
          host: "new.example.org",
          model: input.model,
          dimensions: input.dimensions,
          min_similarity: input.min_similarity,
          spec_id: "spec-new-2",
          key: "ready",
          consented: false,
          in_use: false,
        });
        catalog = { ...catalog, remotes: [saved] };
        return saved;
      },
      embeddingConsentPreview: async (input) => {
        if (useDeferredPreview) {
          return previewDeferred.promise;
        }
        return makeConsentPreview({
          profile: input.profile,
          spec_id: "spec-new-2",
          base_url: "https://new.example.org:8443/v1",
          host: "new.example.org",
          model: "example-embed-v2",
          include_events: input.include_events,
        });
      },
      grantRemoteConsent: async (input) => {
        catalog = {
          ...catalog,
          consent_revision: catalog.consent_revision + 1,
          consent: {
            spec_id: input.expected_spec_id,
            endpoint: "https://new.example.org:8443/v1",
            model: "example-embed-v2",
            allowed_project_count: input.project_ids.length,
            include_events: input.include_events,
            revision: catalog.consent_revision + 1,
            granted_at: Date.now(),
            matched_profile: input.profile,
          },
          remotes: catalog.remotes.map((r) => ({ ...r, consented: true })),
        };
        return catalog.consent!;
      },
      revokeRemoteConsent: async () => ({
        revoked: true,
        revision: catalog.consent_revision + 1,
        turned_off: false,
        daemon: null,
        off_error: appErr("daemon_error", "读取 config.toml 失败", "config_unreadable"),
      }),
    });

    const user = userEvent.setup();
    render(
      <App
        transport={transport}
        initialOptions={{ initialPage: "settings", initialSettingsSection: "search" }}
      />,
    );

    expect(await screen.findByText("api.example.com")).toBeInTheDocument();
    expect(screen.getByText(/配置无效：非本机回环地址必须使用/)).toBeInTheDocument();
    // No delete button for remote profiles (§18.2).
    expect(screen.queryByRole("button", { name: /删除/ })).not.toBeInTheDocument();

    // Open Edit for existing keyed profile -> shows "已保存，留空就不改".
    await user.click(screen.getByRole("button", { name: "编辑" }));
    expect(screen.getByText(/已保存，留空就不改/)).toBeInTheDocument();

    // Change host to new.example.org:8443/v1 -> immediately prompts "换了主机，请重新输入密钥"
    // and blocks saving without a key (§18.2).
    const urlInput = screen.getByLabelText(/接口地址/);
    await user.clear(urlInput);
    await user.type(urlInput, "https://new.example.org:8443/v1");
    expect(screen.getByText("换了主机，请重新输入密钥")).toBeInTheDocument();

    // Leave to another page and come back -> unsaved non-secret fields are preserved (§18.3).
    const mainNav = screen.getByRole("navigation", { name: "主导航" });
    await user.click(within(mainNav).getByRole("button", { name: /待审/ }));
    await user.click(screen.getByRole("button", { name: "设置" }));
    expect(await screen.findByDisplayValue("https://new.example.org:8443/v1")).toBeInTheDocument();

    // Try saving without key -> local key_required error, zero RPC.
    await user.click(screen.getByRole("button", { name: "保存，下一步" }));
    expect(screen.getByText("换了主机，请重新输入密钥。")).toBeInTheDocument();
    expect(transport.saveRemoteProvider).not.toHaveBeenCalled();

    // Enter a secret key and fail on backend -> key input MUST be cleared and secret never leaks (§18.3, §18.4).
    const secretVal = "sk-fabricated-secret-never-leak-999";
    const keyInput = screen.getByLabelText(/密钥/) as HTMLInputElement;
    expect(keyInput.autocomplete).toBe("off");
    expect(keyInput.getAttribute("spellcheck")).toBe("false");
    await user.type(keyInput, secretVal);
    await user.click(screen.getByRole("button", { name: "保存，下一步" }));

    expect(await screen.findByText("接口地址格式无效。")).toBeInTheDocument();
    expect(keyInput.value).toBe("");
    expect(document.body.textContent).not.toContain(secretVal);
    expect(consoleSpy.mock.calls.flat().join(" ")).not.toContain(secretVal);
    expect(consoleErrSpy.mock.calls.flat().join(" ")).not.toContain(secretVal);

    // Re-enter key and succeed -> advances to Step 2.
    await user.type(keyInput, secretVal);
    await user.click(screen.getByRole("button", { name: "保存，下一步" }));
    expect(await screen.findByText("发哪些项目")).toBeInTheDocument();

    // Step 2: default all unchecked, blocked projects disabled, merged project displayed.
    const checkboxes = screen.getAllByRole("checkbox") as HTMLInputElement[];
    expect(checkboxes.every((cb) => !cb.checked)).toBe(true);
    expect(screen.getByText(/含并入/)).toBeInTheDocument();
    expect(screen.getByText("旧项目甲")).toBeInTheDocument();
    expect(screen.getByText("已标记禁止外发，不能选择")).toBeInTheDocument();
    expect(screen.getByText("不知道属于哪个项目，一律不发")).toBeInTheDocument();

    // Select first project and enter Step 3 while preview is pending -> cannot click 同意发送… (§18.2).
    useDeferredPreview = true;
    await user.click(checkboxes[0]!);
    await user.click(screen.getByRole("button", { name: "下一步" }));

    const agreeBtnPending = screen.getByRole("button", { name: "同意发送…" });
    expect(agreeBtnPending).toBeDisabled();
    // Verify canonical + merged child IDs were passed together (§17.3, §17.6).
    await waitFor(() =>
      expect(transport.embeddingConsentPreview).toHaveBeenCalledWith({
        profile: "online",
        project_ids: ["proj-alpha", "proj-alpha-old"],
        include_events: false,
      }),
    );

    // Resolve preview -> shows host + full URL (port/path), every project name, withheld counts.
    await act(async () => {
      previewDeferred.resolve(
        makeConsentPreview({
          profile: "online",
          spec_id: "spec-new-2",
          base_url: "https://new.example.org:8443/v1",
          host: "new.example.org",
          model: "example-embed-v2",
        }),
      );
      await Promise.resolve();
    });

    expect(await screen.findByText(/完整地址：https:\/\/new\.example\.org:8443\/v1/)).toBeInTheDocument();
    expect(screen.getByText("示例项目甲")).toBeInTheDocument();
    expect(screen.getByText("旧项目甲")).toBeInTheDocument();
    expect(screen.getByText(/尚未批准的记忆 2 条/)).toBeInTheDocument();
    expect(screen.getByText(/疑似含敏感信息 1 条/)).toBeInTheDocument();

    // Wrong host keeps button disabled; exact host enables it.
    const hostInput = screen.getByLabelText(/表示你看清楚了/);
    await user.type(hostInput, "wrong.host");
    expect(screen.getByRole("button", { name: "同意发送…" })).toBeDisabled();
    await user.clear(hostInput);
    await user.type(hostInput, "new.example.org");
    expect(screen.getByRole("button", { name: "同意发送…" })).toBeEnabled();

    await user.click(screen.getByRole("button", { name: "同意发送…" }));
    expect(await screen.findByText("已同意，还没有启用。")).toBeInTheDocument();

    // Revoke consent with off_error -> warning separates revoked vs unconfirmed stop.
    await user.click(screen.getByRole("button", { name: "撤销同意" }));
    expect(await screen.findByText(/已撤销外发同意，但没能确认已停用在线供应商/)).toBeInTheDocument();

    consoleSpy.mockRestore();
    consoleErrSpy.mockRestore();
  });

  it("§18.3/§18.4 masking & late response isolation: subpage shows verify button when masked, wipes project names on mask, and discards late project responses", async () => {
    let verified = false;
    const lateProjects = deferred<EmbeddingProjectsView>();
    let returnDeferred = false;

    const transport = createFakeTransport({
      accessPolicy: async () => makeAccessPolicy({ require_terminal: true }),
      presenceStatus: async () =>
        verified
          ? makePresence({ verified: true, expires_at: Date.now() + 300_000, remaining_ms: 300_000 })
          : makePresence({ verified: false }),
      verifyPresence: async () => {
        verified = true;
        return makePresence({
          verified: true,
          expires_at: Date.now() + 300_000,
          remaining_ms: 300_000,
        });
      },
      endVerification: async () => {
        verified = false;
      },
      embeddingCatalog: async () =>
        makeEmbeddingCatalog({
          remotes: [makeRemoteProfile({ profile: "online", consented: false, in_use: false })],
        }),
      embeddingProjects: async () => {
        if (returnDeferred) {
          return lateProjects.promise;
        }
        return makeEmbeddingProjects({
          projects: [
            {
              project_id: "proj-secret-name",
              name: "机密项目名称-不得残留",
              hidden_chars: false,
              merged: [],
              memories: 10,
              events: 20,
              blocked: null,
            },
          ],
        });
      },
    });

    const user = userEvent.setup();
    render(
      <App
        transport={transport}
        initialOptions={{ initialPage: "settings", initialSettingsSection: "search" }}
      />,
    );

    // While masked, clicking "选择发什么…" opens Step 2 showing inline verify button with zero project names.
    await user.click(await screen.findByRole("button", { name: "选择发什么…" }));
    expect(await screen.findByRole("button", { name: "验证后查看" })).toBeInTheDocument();
    expect(document.body.textContent).not.toContain("机密项目名称-不得残留");
    expect(transport.embeddingProjects).not.toHaveBeenCalled();

    // Verify -> loads and displays project name.
    await user.click(screen.getByRole("button", { name: "验证后查看" }));
    expect(await screen.findByText("机密项目名称-不得残留")).toBeInTheDocument();

    // End verification while on Step 2 -> immediately wipes project names and returns to section home!
    await user.click(screen.getByRole("button", { name: /已验证/ }));
    await waitFor(() => {
      expect(document.body.textContent).not.toContain("机密项目名称-不得残留");
      expect(screen.getByRole("button", { name: "选择发什么…" })).toBeInTheDocument();
    });

    // Verify again, start a slow embeddingProjects request, then mask BEFORE it resolves:
    // late response MUST NOT write project names back!
    returnDeferred = true;
    await user.click(screen.getByRole("button", { name: /未验证/ }));
    await waitFor(() => expect(screen.getByRole("button", { name: /已验证/ })).toBeInTheDocument());

    await user.click(screen.getByRole("button", { name: "选择发什么…" }));
    await waitFor(() => expect(transport.embeddingProjects).toHaveBeenCalledTimes(2));

    await user.click(screen.getByRole("button", { name: /已验证/ }));
    await act(async () => {
      lateProjects.resolve(
        makeEmbeddingProjects({
          projects: [
            {
              project_id: "proj-late",
              name: "迟到响应中的项目名",
              hidden_chars: false,
              merged: [],
              memories: 1,
              events: 1,
              blocked: null,
            },
          ],
        }),
      );
      await Promise.resolve();
    });
    expect(document.body.textContent).not.toContain("迟到响应中的项目名");
  });

  it("§18.3/§18.4: renders malicious XSS/bidi project names, URLs, and paths strictly as text; isolates outdated silt per section; handles settings_changed, outcome_unknown, and busy nav lock", async () => {
    const xssProject = `<script>window.__xss=1</script><img src=x onerror="window.__xss=2">\u202eevil`;
    const xssUrl = `https://bad.example.com/<script>alert(1)</script>`;
    const saveGate = deferred<AccessPolicyView>();

    let callNum = 0;
    const transport = createFakeTransport({
      sources: async () => {
        throw appErr("route_not_found", "缺少来源接口", "not_found");
      },
      embeddingCatalog: async () =>
        makeEmbeddingCatalog({
          remotes: [
            makeRemoteProfile({
              profile: "online",
              base_url: xssUrl,
              host: "bad.example.com",
              model: `<img onerror=alert(1)>`,
              consented: false,
              in_use: false,
            }),
          ],
        }),
      embeddingProjects: async () =>
        makeEmbeddingProjects({
          projects: [
            {
              project_id: "proj-xss",
              name: xssProject,
              hidden_chars: false,
              merged: [],
              memories: 3,
              events: 1,
              blocked: null,
            },
          ],
        }),
      setAccessPolicy: async () => {
        callNum += 1;
        if (callNum === 1) {
          return saveGate.promise;
        }
        if (callNum === 2) {
          throw appErr("daemon_error", "设置在别处变了", "settings_changed");
        }
        throw new Error("unstructured IPC disconnect");
      },
    });

    const user = userEvent.setup();
    render(<App transport={transport} initialOptions={{ initialPage: "settings" }} />);

    // Outdated sources route ONLY affects 对话来源; Agent 访问 & 语义搜索 still work (§18.3).
    await openSettingsSection(user, /对话来源/);
    expect(await screen.findByText(/当前后台服务不支持管理对话来源/)).toBeInTheDocument();

    await openSettingsSection(user, /语义搜索/);
    await user.click(await screen.findByRole("button", { name: "选择发什么…" }));
    expect(await screen.findByText(xssProject)).toBeInTheDocument();
    expect(document.querySelectorAll("script, img")).toHaveLength(0);

    // Go back to Agent 访问: in-flight mutation locks section nav and sidebar nav (§18.3).
    await openSettingsSection(user, /Agent 访问/);
    const tierGroup = screen.getByRole("group", { name: "Agent 权限档位" });
    const writeOnlyBtn = within(tierGroup).getByRole("button", { name: /只能提交/ });
    const clickPromise = user.click(writeOnlyBtn);
    await waitFor(() => {
      const mainNav = screen.getByRole("navigation", { name: "主导航" });
      expect(within(mainNav).getByRole("button", { name: /待审/ })).toBeDisabled();
      const nav = screen.getByRole("navigation", { name: "设置分区" });
      expect(within(nav).getByRole("button", { name: /外观/ })).toBeDisabled();
    });

    await act(async () => {
      saveGate.resolve(makeAccessPolicy({ agent_mode: "write_only" }));
      await clickPromise;
    });

    // settings_changed shows notice without auto-retry.
    await user.click(within(tierGroup).getByRole("button", { name: /仅人类可见/ }));
    expect(await screen.findByText(/设置在别处变了/)).toBeInTheDocument();
    expect(transport.setAccessPolicy).toHaveBeenCalledTimes(2);

    // Unstructured rejection on mutation -> OutcomeUnknownBanner (§12.4, §18.3).
    await user.click(within(tierGroup).getByRole("button", { name: /仅人类可见/ }));
    expect(await screen.findByText("不知道有没有成功")).toBeInTheDocument();
    expect(transport.setAccessPolicy).toHaveBeenCalledTimes(3);
  });

  it("§18.2/§18.3: 15s visible poll refreshes sources & embeddingStatus without spawning embeddingCatalog, while focus in 语义搜索 refreshes catalog; Step 3 re-reads preview when scope changes; silt_outdated isolates 语义搜索", async () => {
    const transport = createFakeTransport({
      embeddingCatalog: async () =>
        makeEmbeddingCatalog({
          remotes: [
            makeRemoteProfile({
              profile: "online",
              consented: true,
              in_use: false,
            }),
          ],
          consent: {
            spec_id: "spec-online-1",
            endpoint: "https://api.example.com/v1",
            model: "example-embedding",
            allowed_project_count: 1,
            include_events: false,
            revision: 2,
            granted_at: Date.now() - 10_000,
            matched_profile: "online",
          },
          consent_revision: 2,
        }),
      useRemoteProvider: async () => ({ daemon: "reloaded" as const }),
    });

    vi.useFakeTimers({ shouldAdvanceTime: false });
    render(<App transport={transport} initialOptions={{ initialPage: "settings" }} />);

    await act(async () => {
      await vi.advanceTimersByTimeAsync(50);
    });
    expect(transport.sources).toHaveBeenCalledTimes(1);
    expect(transport.embeddingStatus).toHaveBeenCalledTimes(1);
    expect(transport.embeddingCatalog).toHaveBeenCalledTimes(0);

    // 15s visible poll while in Agent 访问 refreshes sources & embeddingStatus, NOT embeddingCatalog (§18.3).
    await act(async () => {
      await vi.advanceTimersByTimeAsync(15_000);
    });
    expect(transport.sources).toHaveBeenCalledTimes(2);
    expect(transport.embeddingStatus).toHaveBeenCalledTimes(2);
    expect(transport.embeddingCatalog).toHaveBeenCalledTimes(0);

    // Enter 语义搜索 -> runs embeddingCatalog once; then window focus runs it again.
    const nav = screen.getByRole("navigation", { name: "设置分区" });
    await act(async () => {
      fireEvent.click(within(nav).getByRole("button", { name: /语义搜索/ }));
      await vi.advanceTimersByTimeAsync(50);
    });
    expect(transport.embeddingCatalog).toHaveBeenCalledTimes(1);

    await act(async () => {
      fireEvent(window, new Event("focus"));
      await vi.advanceTimersByTimeAsync(50);
    });
    expect(transport.embeddingCatalog).toHaveBeenCalledTimes(2);

    // Consented remote offers "改用它" and switches on click.
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "改用它" }));
      await vi.advanceTimersByTimeAsync(50);
    });
    expect(transport.useRemoteProvider).toHaveBeenCalledWith({
      profile: "online",
      expected_spec_id: "spec-online-1",
      expected_consent_revision: 2,
      expected_config: {
        state: "builtin",
        active_profile: "qwen3-embedding-0.6b",
        active_model: "qwen3-embedding-0.6b",
      },
    });
  });

  it("§18.2/§18.3: silt_outdated isolates 语义搜索 while 运行状态 & 外观 stay healthy; Step 3 re-reads preview when include_events toggles", async () => {
    const outdatedTransport = createFakeTransport({
      daemonStatus: async () => makeDaemonStatus({ active_memories: 77 }),
      embeddingCatalog: async () => {
        throw appErr("route_not_found", "当前安装的 silt 版本较旧。", "silt_outdated");
      },
    });
    const user = userEvent.setup();
    const { unmount } = render(
      <App
        transport={outdatedTransport}
        initialOptions={{ initialPage: "settings", initialSettingsSection: "search" }}
      />,
    );

    expect(await screen.findByText(/当前安装的 silt 版本较旧/)).toBeInTheDocument();
    await openSettingsSection(user, /运行状态/);
    expect(await screen.findByText("77")).toBeInTheDocument();
    await openSettingsSection(user, /外观/);
    expect(await screen.findByRole("button", { name: "深色" })).toBeInTheDocument();
    unmount();

    // Verify Step 3 re-reads preview when returning to Step 2 and changing include_events (§18.2).
    const wizardTransport = createFakeTransport({
      embeddingCatalog: async () =>
        makeEmbeddingCatalog({
          remotes: [makeRemoteProfile({ profile: "online", consented: false, in_use: false })],
        }),
      embeddingConsentPreview: async (input) =>
        makeConsentPreview({
          profile: input.profile,
          include_events: input.include_events,
          stats: {
            memories: 20,
            memory_chars: 3200,
            events: input.include_events ? 300 : 0,
            event_chars: input.include_events ? 48_000 : 0,
            withheld_unapproved: 0,
            withheld_secret: 0,
          },
        }),
    });

    render(
      <App
        transport={wizardTransport}
        initialOptions={{ initialPage: "settings", initialSettingsSection: "search" }}
      />,
    );

    await user.click(await screen.findByRole("button", { name: "选择发什么…" }));
    const checkboxes = await screen.findAllByRole("checkbox");
    await user.click(checkboxes[0]!);
    await user.click(screen.getByRole("button", { name: "下一步" }));
    expect(await screen.findByText("只有记忆，不发对话")).toBeInTheDocument();
    expect(wizardTransport.embeddingConsentPreview).toHaveBeenCalledTimes(1);

    await user.click(screen.getByRole("button", { name: "上一步" }));
    await user.click(screen.getByRole("button", { name: "记忆和对话都发" }));
    await user.click(screen.getByRole("button", { name: "下一步" }));
    expect(await screen.findByText("记忆和对话")).toBeInTheDocument();
    expect(screen.getByText(/300 条消息/)).toBeInTheDocument();
    expect(wizardTransport.embeddingConsentPreview).toHaveBeenCalledTimes(2);
  });

  it("does not present last known values as current after a failed refresh", () => {
    const err = appErr("daemon_unavailable", "读取失败");
    expect(summarizeAccessSection(makeAccessPolicy(), true)).toBe("没有读到");
    expect(
      summarizeEmbeddingSection(makeEmbeddingCatalog(), makeEmbeddingStatus(), false, err, null),
    ).toBe("没有读到");
  });

  it("an in-use provider without consent says nothing is sent and offers the consent flow", async () => {
    const user = userEvent.setup();
    const remote = makeRemoteProfile({ in_use: true, consented: false });
    const transport = createFakeTransport({
      embeddingCatalog: vi.fn(async () =>
        makeEmbeddingCatalog({ remotes: [remote], consent: null }),
      ),
    });
    render(<App transport={transport} initialOptions={{ initialPage: "settings" }} />);
    await openSettingsSection(user, /语义搜索/);

    expect(await screen.findByText("已选用，但还没有同意发送，现在不会发出任何内容")).toBeTruthy();
    expect(screen.queryByText(/正在使用，内容会发到/)).toBeNull();
    expect(screen.queryByRole("button", { name: "撤销同意" })).toBeNull();
    expect(screen.getByRole("button", { name: "选择发什么…" })).toBeTruthy();
  });

  it("says the download finished when it completed just before the pause arrived", async () => {
    const user = userEvent.setup();
    const model = "multilingual-e5-small";
    const transport = createFakeTransport({
      downloadStatus: vi.fn(
        async (): Promise<ModelDownloadStatusView> => ({
          state: "downloading",
          model,
          downloaded_bytes: 10,
          total_bytes: 100,
        }),
      ),
      pauseModelDownload: vi.fn(
        async (): Promise<ModelDownloadStatusView> => ({
          state: "completed",
          model,
          total_bytes: 100,
        }),
      ),
    });
    render(<App transport={transport} initialOptions={{ initialPage: "settings" }} />);
    await openSettingsSection(user, /语义搜索/);
    await user.click(await screen.findByRole("button", { name: "暂停" }));
    expect(await screen.findByText(`${model} 已下载完成，核对无误。`)).toBeTruthy();
    expect(screen.queryByText(/已暂停下载/)).toBeNull();
  });
});

describe("D3 review regressions (Blockers 1, 2, 3, 6, 8 & suggestions)", () => {
  const remoteInUse = makeRemoteProfile({ in_use: true, consented: true });
  const baseConsent = {
    spec_id: remoteInUse.spec_id,
    endpoint: remoteInUse.base_url,
    model: remoteInUse.model,
    allowed_project_count: 2,
    include_events: false,
    revision: 1,
    granted_at: 1,
    matched_profile: null as string | null,
  };
  const remoteActiveStatus = makeEmbeddingStatus({
    model: remoteInUse.model,
    remote: {
      spec_id: remoteInUse.spec_id,
      host: remoteInUse.host,
      consented: true,
      allowed_projects: 2,
      include_events: false,
      withheld_unapproved: 0,
      withheld_secret: 0,
      requests_sent: 17,
      chars_sent: 305,
    },
  });
  const offConfig = {
    state: "off" as const,
    active_model: null,
    active_profile: null,
    reason: null,
    reason_message: null,
  };
  const remoteConfig = {
    ...offConfig,
    state: "remote" as const,
    active_profile: remoteInUse.profile,
    active_model: remoteInUse.model,
  };

  function renderSearch(t: ReturnType<typeof createFakeTransport>) {
    render(
      <App
        transport={t}
        initialOptions={{ initialPage: "settings", initialSettingsSection: "search" }}
      />,
    );
    return userEvent.setup();
  }

  it("Blocker 2a: can still see and revoke consent independently when embeddingCatalog (list) fails", async () => {
    const t = createFakeTransport({
      embeddingStatus: async () => remoteActiveStatus,
      embeddingConsentSummary: async () => ({ consent: baseConsent, consent_revision: 1 }),
      embeddingCatalog: async () => {
        throw appErr("daemon_error", "没读到列表", "silt_read_failed");
      },
    });
    const user = renderSearch(t);
    await screen.findByText("没读到列表");
    expect(await screen.findByText(/仍然同意向/)).toBeInTheDocument();
    const revokeBtn = screen.getByRole("button", { name: "撤销同意" });
    await user.click(revokeBtn);
    expect(t.revokeRemoteConsent).toHaveBeenCalledWith({ expected_consent_revision: 1 });
  });

  it("Blocker 2b: shows standalone revoke row when active consent has no matching profile in list, and allows revoke even when consent summary also fails", async () => {
    const t1 = createFakeTransport({
      embeddingConsentSummary: async () => ({ consent: baseConsent, consent_revision: 1 }),
      embeddingCatalog: async () =>
        makeEmbeddingCatalog({
          config: offConfig,
          models: [],
          remotes: [],
          consent: { ...baseConsent, matched_profile: null },
        }),
    });
    const { unmount } = render(
      <App
        transport={t1}
        initialOptions={{ initialPage: "settings", initialSettingsSection: "search" }}
      />,
    );
    expect(await screen.findByText(/仍然同意向/)).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "撤销同意" })).toBeEnabled();
    unmount();

    const t2 = createFakeTransport({
      embeddingConsentSummary: async () => {
        throw appErr("daemon_error", "读取同意概要失败");
      },
      embeddingCatalog: async () => {
        throw appErr("route_not_found", "旧版 silt", "silt_outdated");
      },
    });
    const user = renderSearch(t2);
    expect(await screen.findByText(/外发同意状态：没有读到/)).toBeInTheDocument();
    await user.click(screen.getByRole("button", { name: "撤销同意" }));
    expect(t2.revokeRemoteConsent).toHaveBeenCalledWith({ expected_consent_revision: null });
  });

  it("Blocker 3a: when off persists in config but daemon reload fails, UI shows mismatch, keyword-only is NOT pressed, and retry calls disableEmbedding again", async () => {
    let disabled = false;
    const t = createFakeTransport({
      embeddingStatus: async () => remoteActiveStatus,
      embeddingConsentSummary: async () => ({ consent: baseConsent, consent_revision: 1 }),
      embeddingCatalog: async () =>
        makeEmbeddingCatalog({
          config: disabled ? offConfig : remoteConfig,
          models: [],
          remotes: [{ ...remoteInUse, in_use: !disabled }],
          consent: { ...baseConsent, matched_profile: "online" },
        }),
      disableEmbedding: async () => {
        disabled = true;
        return { daemon: "failed" as const };
      },
    });
    const user = renderSearch(t);
    await user.click(await screen.findByRole("button", { name: /只用关键词.*不加载/ }));
    await screen.findByText(/但暂未确认新配置已生效，请刷新核对状态/);

    const kwBtn = screen.getByRole("button", { name: /只用关键词.*不加载/ });
    expect(kwBtn.getAttribute("aria-pressed")).toBe("false");
    expect(await screen.findByText(/配置已停用，但后台服务还在运行/)).toBeInTheDocument();

    // Both "再试一次" button and clicking "只用关键词" can retry disableEmbedding!
    await user.click(screen.getByRole("button", { name: "再试一次" }));
    expect(t.disableEmbedding).toHaveBeenCalledTimes(2);
    await user.click(kwBtn);
    expect(t.disableEmbedding).toHaveBeenCalledTimes(3);
  });

  it("Blocker 3b: unreadable config never claims embedding is disabled, and allows disabling when list fails", async () => {
    const t1 = createFakeTransport({
      embeddingStatus: async () => remoteActiveStatus,
      embeddingCatalog: async () =>
        makeEmbeddingCatalog({
          config: {
            state: "unreadable",
            reason: "config_unreadable",
            reason_message: "无法读取 config.toml",
            active_profile: null,
            active_model: null,
          },
          models: [],
          remotes: [],
        }),
    });
    const { unmount } = render(
      <App
        transport={t1}
        initialOptions={{ initialPage: "settings", initialSettingsSection: "search" }}
      />,
    );
    expect(await screen.findByText(/无法读取配置文件/)).toBeInTheDocument();
    expect(screen.queryByText(/当前只用关键词搜索/)).toBeNull();
    expect(screen.queryByText(/配置已停用/)).toBeNull();
    unmount();

    const t2 = createFakeTransport({
      embeddingStatus: async () => remoteActiveStatus,
      embeddingCatalog: async () => {
        throw appErr("daemon_error", "读取列表失败", "silt_read_failed");
      },
    });
    const user = renderSearch(t2);
    await user.click(await screen.findByRole("button", { name: /停用向量/ }));
    expect(t2.disableEmbedding).toHaveBeenCalledWith({ expected_config: null });
  });

  it("a selected provider that the daemon is not running is not shown as in use", async () => {
    const t = createFakeTransport({
      embeddingStatus: async () =>
        makeEmbeddingStatus({ state: { state: "off" }, model: null, dimensions: null, remote: null }),
      embeddingCatalog: async () =>
        makeEmbeddingCatalog({
          config: remoteConfig,
          models: [],
          remotes: [remoteInUse],
          consent: { ...baseConsent, matched_profile: "online" },
        }),
    });
    renderSearch(t);
    expect(await screen.findByText("配置选着它，但后台服务现在没有在用")).toBeInTheDocument();
    expect(screen.queryByText(/正在使用，内容会发到/)).toBeNull();
    expect(screen.queryByText("使用中")).toBeNull();
    expect(screen.getByRole("button", { name: "撤销同意" })).toBeInTheDocument();
  });

  it("Blocker 3c: revocation takes effect immediately in UI and stays revoked even if subsequent list refresh fails or pre-revoke read returns late", async () => {
    let revoked = false;
    const lateCatalog = deferred<ReturnType<typeof makeEmbeddingCatalog>>();
    let catalogCall = 0;

    const t = createFakeTransport({
      embeddingConsentSummary: async () =>
        revoked
          ? { consent: null, consent_revision: 2 }
          : { consent: baseConsent, consent_revision: 1 },
      embeddingStatus: async () =>
        revoked
          ? makeEmbeddingStatus({
              state: { state: "awaiting_consent" },
              remote: { ...remoteActiveStatus.remote!, consented: false },
            })
          : remoteActiveStatus,
      embeddingCatalog: async () => {
        catalogCall += 1;
        if (catalogCall === 2) {
          return lateCatalog.promise;
        }
        if (revoked) {
          throw appErr("daemon_error", "列表错误", "silt_read_failed");
        }
        return makeEmbeddingCatalog({
          config: remoteConfig,
          models: [],
          remotes: [remoteInUse],
          consent: { ...baseConsent, matched_profile: "online" },
        });
      },
      revokeRemoteConsent: async () => {
        revoked = true;
        return {
          revoked: true,
          revision: 2,
          turned_off: false,
          daemon: null,
          off_error: appErr("daemon_error", "列表错误", "silt_read_failed"),
        };
      },
    });
    const user = renderSearch(t);
    await screen.findByText(/正在使用，内容会发到/);

    // Trigger a focus catalog read right before revoke so it resolves late after revoke.
    fireEvent(window, new Event("focus"));
    await waitFor(() => expect(catalogCall).toBe(2));

    await user.click(screen.getByRole("button", { name: "撤销同意" }));
    await screen.findByText(/已撤销外发同意，但没能确认已停用/);

    // Immediately shows unconsented state — NOT "正在使用，内容会发到" and NOT "撤销同意".
    expect(screen.queryByText(/正在使用，内容会发到/)).toBeNull();
    expect(screen.queryByRole("button", { name: "撤销同意" })).toBeNull();
    expect(screen.getByText(/已选用，但还没有同意发送/)).toBeInTheDocument();

    // Late pre-revoke catalog response resolving MUST NOT revert UI back to consented/sending!
    await act(async () => {
      lateCatalog.resolve(
        makeEmbeddingCatalog({
          config: remoteConfig,
          models: [],
          remotes: [remoteInUse],
          consent: { ...baseConsent, matched_profile: "online" },
        }),
      );
      await Promise.resolve();
    });
    expect(screen.queryByText(/正在使用，内容会发到/)).toBeNull();
    expect(screen.queryByRole("button", { name: "撤销同意" })).toBeNull();
  });

  it("Blocker 3d: failed status refresh clears previous progress/stats and reports 没有读到计算进度", async () => {
    let fail = false;
    const t = createFakeTransport({
      embeddingConsentSummary: async () => ({ consent: baseConsent, consent_revision: 1 }),
      embeddingStatus: async () => {
        if (fail) {
          throw appErr("daemon_error", "进度读取失败", "status_failed");
        }
        return remoteActiveStatus;
      },
      embeddingCatalog: async () =>
        makeEmbeddingCatalog({
          config: remoteConfig,
          models: [],
          remotes: [remoteInUse],
          consent: { ...baseConsent, matched_profile: "online" },
        }),
    });
    renderSearch(t);
    await screen.findByText(/已发出 17 次请求/);

    fail = true;
    await act(async () => {
      window.dispatchEvent(new Event("focus"));
    });
    await waitFor(() => expect(t.embeddingStatus.mock.calls.length).toBeGreaterThanOrEqual(2));

    expect(await screen.findByText(/没有读到计算进度/)).toBeInTheDocument();
    expect(screen.queryByText(/已发出 17 次请求/)).toBeNull();
    expect(screen.queryByText(/全部内容都已算完/)).toBeNull();
  });

  it("Blocker 1: already-selected unconsented profile explains in Step 3 it will stop first, always toasts 已同意，还没有启用, and handles remote_still_active truthfully", async () => {
    let failStillActive = true;
    let granted = false;
    const t = createFakeTransport({
      embeddingConsentSummary: async () =>
        granted
          ? { consent: { ...baseConsent, revision: 2 }, consent_revision: 2 }
          : { consent: null, consent_revision: 1 },
      embeddingStatus: async () =>
        granted
          ? makeEmbeddingStatus({ state: { state: "off" }, model: null, remote: null })
          : makeEmbeddingStatus({
              state: { state: "awaiting_consent" },
              remote: { ...remoteActiveStatus.remote!, consented: false },
            }),
      embeddingCatalog: async () =>
        makeEmbeddingCatalog({
          config: granted ? offConfig : remoteConfig,
          models: [],
          remotes: [{ ...remoteInUse, in_use: !granted, consented: granted }],
          consent: granted ? { ...baseConsent, revision: 2, matched_profile: "online" } : null,
          consent_revision: granted ? 2 : 1,
        }),
      grantRemoteConsent: async () => {
        if (failStillActive) {
          failStillActive = false;
          throw appErr(
            "daemon_error",
            "没能先停用当前在线供应商，没有提交同意。",
            "remote_still_active",
          );
        }
        granted = true;
        return { ...baseConsent, revision: 2, matched_profile: "online" };
      },
    });
    const user = renderSearch(t);
    await user.click(await screen.findByRole("button", { name: "选择发什么…" }));
    // Suggestion: entering from Step 2 uses title "选择发什么" (§18.2).
    expect(screen.getByRole("heading", { name: "选择发什么" })).toBeInTheDocument();

    await user.click((await screen.findAllByRole("checkbox"))[0]!);
    await user.click(screen.getByRole("button", { name: "下一步" }));

    // Step 3 explicitly notes that the selected provider will be stopped first (§18.2).
    expect(await screen.findByText(/同意时会先停用它.*改用它/)).toBeInTheDocument();

    await user.type(await screen.findByLabelText(/表示你看清楚了/), remoteInUse.host);
    await user.click(screen.getByRole("button", { name: "同意发送…" }));
    expect(await screen.findByText(/没有提交同意/)).toBeInTheDocument();

    // Retry consent succeeds -> ALWAYS says "已同意，还没有启用。", offers "改用它", does NOT auto-use.
    await user.click(screen.getByRole("button", { name: "同意发送…" }));
    expect(await screen.findByText("已同意，还没有启用。")).toBeInTheDocument();
    expect(await screen.findByRole("button", { name: "改用它" })).toBeInTheDocument();
    expect(t.useRemoteProvider).not.toHaveBeenCalled();

    // Clicking "改用它" sends expected_consent_revision (Task 7).
    await user.click(screen.getByRole("button", { name: "改用它" }));
    expect(t.useRemoteProvider).toHaveBeenCalledWith(
      expect.objectContaining({
        profile: "online",
        expected_spec_id: remoteInUse.spec_id,
        expected_consent_revision: 2,
      }),
    );
  });

  it("Blocker 6: setAccessPolicy sends ONLY the clicked field (null for the other field)", async () => {
    let policy = makeAccessPolicy({ agent_mode: "full", require_terminal: false });
    const t = createFakeTransport({
      accessPolicy: async () => policy,
      setAccessPolicy: async (input) => {
        policy = makeAccessPolicy({
          agent_mode: input.agent_mode ?? policy.agent_mode,
          require_terminal: input.require_terminal ?? policy.require_terminal,
        });
        return policy;
      },
    });
    const user = userEvent.setup();
    render(<App transport={t} initialOptions={{ initialPage: "settings" }} />);

    await screen.findByRole("heading", { name: "Agent 访问" });
    const tierGroup = screen.getByRole("group", { name: "Agent 权限档位" });
    await user.click(within(tierGroup).getByRole("button", { name: /只能提交/ }));
    expect(t.setAccessPolicy).toHaveBeenNthCalledWith(1, {
      expected: { agent_mode: "full", require_terminal: false },
      agent_mode: "write_only",
      require_terminal: null,
    });

    await user.click(screen.getByRole("switch", { name: "看正文前先验证" }));
    expect(t.setAccessPolicy).toHaveBeenNthCalledWith(2, {
      expected: { agent_mode: "write_only", require_terminal: false },
      agent_mode: null,
      require_terminal: true,
    });
  });

  it("Blocker 8a: late initial idle downloadStatus reply does NOT cancel new download or stop 500ms polling", async () => {
    const lateIdle = deferred<ModelDownloadStatusView>();
    let dlCalls = 0;
    const t = createFakeTransport({
      downloadStatus: () => {
        dlCalls += 1;
        if (dlCalls === 1) {
          return lateIdle.promise;
        }
        return Promise.resolve({
          state: "downloading",
          model: "multilingual-e5-small",
          downloaded_bytes: 50,
          total_bytes: 123,
        });
      },
      startModelDownload: async (input) => ({
        state: "downloading",
        model: input.model,
        downloaded_bytes: 12,
        total_bytes: 123,
      }),
    });
    vi.useFakeTimers({ shouldAdvanceTime: false });
    render(
      <App
        transport={t}
        initialOptions={{ initialPage: "settings", initialSettingsSection: "search" }}
      />,
    );
    await act(async () => {
      await vi.advanceTimersByTimeAsync(50);
    });

    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "下载" }));
      await Promise.resolve();
      await Promise.resolve();
    });
    expect(screen.getByRole("button", { name: "暂停" })).toBeInTheDocument();

    // Resolve stale initial idle response -> MUST be discarded!
    await act(async () => {
      lateIdle.resolve({ state: "idle" });
      await Promise.resolve();
    });
    expect(screen.getByRole("button", { name: "暂停" })).toBeInTheDocument();

    // Polling continues every 500ms!
    await act(async () => {
      await vi.advanceTimersByTimeAsync(500);
    });
    expect(dlCalls).toBeGreaterThanOrEqual(2);
  });

  it("Blocker 8b: pause returning failed shows ONLY failure toast (never 已暂停下载)", async () => {
    const model = "multilingual-e5-small";
    const t = createFakeTransport({
      downloadStatus: async () => ({
        state: "downloading",
        model,
        downloaded_bytes: 10,
        total_bytes: 100,
      }),
      pauseModelDownload: async () => ({
        state: "failed",
        model,
        code: "download_failed",
        message: "下载意外中断",
      }),
    });
    const user = renderSearch(t);
    await user.click(await screen.findByRole("button", { name: "暂停" }));
    expect(await screen.findByText(`${model} 下载失败：下载意外中断`)).toBeInTheDocument();
    expect(screen.queryByText(/已暂停下载/)).toBeNull();
  });

  it("Suggestions: per-provider non-secret drafts do not clobber each other, edit wizard title is 编辑在线供应商, and source error count appears once", async () => {
    const t = createFakeTransport({
      sources: async () =>
        makeSourcesView({
          sources: [
            makeSourceStatus({
              provider: "claude_code",
              display_name: "Claude Code",
              error_count: 2,
            }),
          ],
        }),
      embeddingCatalog: async () =>
        makeEmbeddingCatalog({
          remotes: [
            makeRemoteProfile({ profile: "online", base_url: "https://one.example.com/v1" }),
          ],
        }),
    });
    const user = renderSearch(t);

    await user.click(await screen.findByRole("button", { name: "添加…" }));
    expect(screen.getByRole("heading", { name: "添加在线供应商" })).toBeInTheDocument();
    await user.type(screen.getByLabelText(/接口地址/), "https://draft-new.example.org/v1");
    await user.click(screen.getByRole("button", { name: "语义搜索" }));

    // Edit existing remote -> distinct title "编辑在线供应商" and independent draft!
    await user.click(screen.getByRole("button", { name: "编辑" }));
    expect(screen.getByRole("heading", { name: "编辑在线供应商" })).toBeInTheDocument();
    const editUrl = screen.getByLabelText(/接口地址/);
    await user.clear(editUrl);
    await user.type(editUrl, "https://edited-one.example.com/v1");
    await user.click(screen.getByRole("button", { name: "语义搜索" }));

    // Return to Add -> original new-provider draft is STILL intact!
    await user.click(screen.getByRole("button", { name: "添加…" }));
    expect(screen.getByDisplayValue("https://draft-new.example.org/v1")).toBeInTheDocument();
    await user.click(screen.getByRole("button", { name: "语义搜索" }));

    // Return to Edit -> edited draft is STILL intact!
    await user.click(screen.getByRole("button", { name: "编辑" }));
    expect(screen.getByDisplayValue("https://edited-one.example.com/v1")).toBeInTheDocument();

    // Check Sources section shows error file count only once.
    await openSettingsSection(user, /对话来源/);
    const errMentions = await screen.findAllByText(/2 个(文件|出错)/);
    expect(errMentions).toHaveLength(1);
  });
});

describe("D3 review round 2 regressions (§17.4, §18.2, §18.3)", () => {
  const remoteInUse = makeRemoteProfile({ in_use: true, consented: true });
  const baseConsent = {
    spec_id: remoteInUse.spec_id,
    endpoint: remoteInUse.base_url,
    model: remoteInUse.model,
    allowed_project_count: 2,
    include_events: false,
    revision: 1,
    granted_at: 1,
    matched_profile: null as string | null,
  };
  const remoteActiveStatus = makeEmbeddingStatus({
    model: remoteInUse.model,
    remote: {
      spec_id: remoteInUse.spec_id,
      host: remoteInUse.host,
      consented: true,
      allowed_projects: 2,
      include_events: false,
      withheld_unapproved: 0,
      withheld_secret: 0,
      requests_sent: 17,
      chars_sent: 305,
    },
  });
  const offConfig = {
    state: "off" as const,
    active_model: null,
    active_profile: null,
    reason: null,
    reason_message: null,
  };
  const remoteConfig = {
    ...offConfig,
    state: "remote" as const,
    active_profile: remoteInUse.profile,
    active_model: remoteInUse.model,
  };
  const offStatus = makeEmbeddingStatus({
    state: { state: "off" },
    model: null,
    dimensions: null,
    remote: null,
  });

  function cat(rev = 1, yes = true, selected = true) {
    return makeEmbeddingCatalog({
      config: selected ? remoteConfig : offConfig,
      models: [],
      remotes: [{ ...remoteInUse, in_use: selected, consented: yes }],
      consent: yes ? { ...baseConsent, revision: rev } : null,
      consent_revision: rev,
    });
  }

  function renderSearch(t: ReturnType<typeof createFakeTransport>) {
    render(
      <App
        transport={t}
        initialOptions={{ initialPage: "settings", initialSettingsSection: "search" }}
      />,
    );
    return userEvent.setup();
  }

  it("Item 2a: confirmed revocation rev2 allows rev3 once list and summary refresh", async () => {
    let rev = 1;
    const t = createFakeTransport({
      embeddingCatalog: async () => cat(rev, rev !== 2, rev === 1),
      embeddingConsentSummary: async () => ({
        consent: rev === 2 ? null : { ...baseConsent, revision: rev },
        consent_revision: rev,
      }),
      embeddingStatus: async () => (rev === 1 ? remoteActiveStatus : offStatus),
      revokeRemoteConsent: async () => ({
        revoked: true,
        revision: ++rev,
        turned_off: true,
        daemon: "reloaded",
        off_error: null,
      }),
    });
    const user = renderSearch(t);
    await user.click(await screen.findByRole("button", { name: "撤销同意" }));
    await screen.findByRole("button", { name: "选择发什么…" });

    rev = 3;
    await act(async () => {
      window.dispatchEvent(new Event("focus"));
    });
    await user.click(await screen.findByRole("button", { name: "改用它" }));
    expect(t.useRemoteProvider).toHaveBeenCalledWith(
      expect.objectContaining({ expected_consent_revision: 3 }),
    );
  });

  it("Item 2b: summary newer (rev3) after revoke while list fails derives consented on stale profile row without duplicate standalone row", async () => {
    let rev = 1;
    const t = createFakeTransport({
      embeddingCatalog: async () => {
        if (rev === 3) throw appErr("daemon_error", "列表错误");
        return cat(rev, rev !== 2, rev === 1);
      },
      embeddingConsentSummary: async () => ({
        consent: rev === 2 ? null : { ...baseConsent, revision: rev },
        consent_revision: rev,
      }),
      embeddingStatus: async () => (rev === 1 ? remoteActiveStatus : offStatus),
      revokeRemoteConsent: async () => ({
        revoked: true,
        revision: ++rev,
        turned_off: true,
        daemon: "reloaded",
        off_error: null,
      }),
    });
    const user = renderSearch(t);
    await user.click(await screen.findByRole("button", { name: "撤销同意" }));
    await screen.findByRole("button", { name: "选择发什么…" });

    rev = 3;
    await act(async () => {
      window.dispatchEvent(new Event("focus"));
    });
    const useBtn = await screen.findByRole("button", { name: "改用它" });
    expect(screen.queryByText(/已保存配置，还没有同意发送/)).toBeNull();
    expect(screen.queryByText(/仍然同意向/)).toBeNull();
    await user.click(useBtn);
    expect(t.useRemoteProvider).toHaveBeenCalledWith(
      expect.objectContaining({ expected_consent_revision: 3 }),
    );
  });

  it("Item 2c: rev2 summary (revoked) cancels stale rev1 list consent on profile row", async () => {
    const t = createFakeTransport({
      embeddingCatalog: async () => cat(1, true, false),
      embeddingStatus: async () => offStatus,
      embeddingConsentSummary: async () => ({ consent: null, consent_revision: 2 }),
    });
    renderSearch(t);
    await screen.findByText(remoteInUse.host);
    expect(screen.queryByRole("button", { name: "改用它" })).toBeNull();
    expect(screen.getByRole("button", { name: "选择发什么…" })).toBeInTheDocument();
  });

  it("Item 2d: newer list consent (rev3) overrides older summary (rev2 revoked) and derives profile consented solely from effective consent", async () => {
    const t = createFakeTransport({
      // Deliberately set raw `remote.consented = false` on list to prove UI derives consented from `effectiveConsent.spec_id`.
      embeddingCatalog: async () =>
        makeEmbeddingCatalog({
          config: offConfig,
          models: [],
          remotes: [{ ...remoteInUse, in_use: false, consented: false }],
          consent: { ...baseConsent, revision: 3 },
          consent_revision: 3,
        }),
      embeddingStatus: async () => offStatus,
      embeddingConsentSummary: async () => ({ consent: null, consent_revision: 2 }),
    });
    const user = renderSearch(t);
    const useBtn = await screen.findByRole("button", { name: "改用它" });
    expect(screen.queryByText(/已保存配置，还没有同意发送/)).toBeNull();
    await user.click(useBtn);
    expect(t.useRemoteProvider).toHaveBeenCalledWith(
      expect.objectContaining({ expected_consent_revision: 3 }),
    );
  });

  it("Item 1a: remote matching compares spec_id (different spec_id with same host/model is mismatch; null spec_id is unknown)", async () => {
    // Different spec_id (e.g. different dimensions) with same host/model -> mismatch.
    const diffSpec = analyzeEmbeddingRuntimeSync({
      catalog: cat(1, true, true),
      status: {
        ...remoteActiveStatus,
        dimensions: 512,
        remote: { ...remoteActiveStatus.remote!, spec_id: "spec-other-dims" },
      },
      statusLoading: false,
      statusError: null,
      reloadingRuntime: false,
    });
    expect(diffSpec.kind).toBe("mismatch");

    // spec_id === null (older daemon) -> remote_spec_unknown, claims neither matched nor mismatched.
    const unknownSpec = analyzeEmbeddingRuntimeSync({
      catalog: cat(1, true, true),
      status: {
        ...remoteActiveStatus,
        remote: { ...remoteActiveStatus.remote!, spec_id: null },
      },
      statusLoading: false,
      statusError: null,
      reloadingRuntime: false,
    });
    expect(unknownSpec.kind).toBe("remote_spec_unknown");
    if (unknownSpec.kind === "remote_spec_unknown") {
      expect(unknownSpec.title).toContain("没能确认后台在用哪一份");
    }

    // Verify rendered UI for spec_id === null: shows "没能确认后台在用哪一份", neither "使用中" nor "配置与运行不一致".
    const t = createFakeTransport({
      embeddingCatalog: async () => cat(1, true, true),
      embeddingConsentSummary: async () => ({ consent: baseConsent, consent_revision: 1 }),
      embeddingStatus: async () => ({
        ...remoteActiveStatus,
        remote: { ...remoteActiveStatus.remote!, spec_id: null },
      }),
    });
    renderSearch(t);
    expect((await screen.findAllByText(/没能确认后台在用哪一份/)).length).toBeGreaterThanOrEqual(1);
    expect(screen.queryByText("使用中")).toBeNull();
    expect(screen.queryByText("配置与运行不一致")).toBeNull();
    expect(screen.queryByText(/已发出 17 次请求/)).toBeNull();
  });

  it("Item 1b: selected consented remote while daemon is awaiting_consent or consented=false is mismatch with retry calling useRemoteProvider", async () => {
    const t = createFakeTransport({
      embeddingCatalog: async () => cat(1, true, true),
      embeddingConsentSummary: async () => ({ consent: baseConsent, consent_revision: 1 }),
      embeddingStatus: async () => ({
        ...remoteActiveStatus,
        state: { state: "awaiting_consent" },
        remote: { ...remoteActiveStatus.remote!, consented: false },
      }),
    });
    const user = renderSearch(t);
    expect(await screen.findByText("配置与后台实际运行不一致")).toBeInTheDocument();
    expect(screen.queryByText("使用中")).toBeNull();

    const retryBtn = screen.getByRole("button", { name: "再试一次" });
    await user.click(retryBtn);
    expect(t.useRemoteProvider).toHaveBeenCalledWith(
      expect.objectContaining({
        profile: remoteInUse.profile,
        expected_spec_id: remoteInUse.spec_id,
        expected_consent_revision: 1,
      }),
    );
  });

  it("Item 1c: selected unconsented remote while daemon is awaiting_consent (matching spec_id) is normal, not mismatch", async () => {
    const t = createFakeTransport({
      embeddingCatalog: async () => cat(1, false, true),
      embeddingConsentSummary: async () => ({ consent: null, consent_revision: 1 }),
      embeddingStatus: async () => ({
        ...remoteActiveStatus,
        state: { state: "awaiting_consent" },
        remote: { ...remoteActiveStatus.remote!, consented: false },
      }),
    });
    renderSearch(t);
    await screen.findByText(/已选用，但还没有同意发送/);
    expect(screen.queryByText("配置与后台实际运行不一致")).toBeNull();
    expect(screen.queryByText("配置与运行不一致")).toBeNull();
    expect(screen.queryByText("使用中")).toBeNull();
    expect(screen.getByRole("button", { name: "选择发什么…" })).toBeInTheDocument();
  });

  it("Item 1d: config off + runtime config_invalid is not confirmed off and is mismatch", () => {
    const invalidStatus = {
      ...offStatus,
      state: { state: "config_invalid" as const, reason: "x", reason_message: "配置语法错" },
    };
    expect(isKeywordOnlyConfirmed(cat(2, false, false), invalidStatus, null)).toBe(false);
    const sync = analyzeEmbeddingRuntimeSync({
      catalog: cat(2, false, false),
      status: invalidStatus,
      statusLoading: false,
      statusError: null,
      reloadingRuntime: false,
    });
    expect(sync.kind).toBe("mismatch");
  });

  it("Item 3a: normal builtin does not show mismatch before entering the search tab (list not yet fetched)", async () => {
    const t = createFakeTransport({
      embeddingStatus: async () => makeEmbeddingStatus(),
      embeddingCatalog: async () => makeEmbeddingCatalog(),
    });
    render(
      <App
        transport={t}
        initialOptions={{ initialPage: "settings", initialSettingsSection: "access" }}
      />,
    );
    const nav = await screen.findByRole("navigation", { name: "设置分区" });
    await waitFor(() => expect(t.embeddingStatus).toHaveBeenCalled());
    await act(async () => {
      await Promise.resolve();
    });
    expect(t.embeddingCatalog).not.toHaveBeenCalled();
    expect(screen.queryByText("配置与运行不一致")).toBeNull();
    expect(within(nav).getByRole("button", { name: /语义搜索/ })).toHaveTextContent("内置模型");
  });

  it("Item 3b: failed status does not present keyword-only as current in detail or left nav", async () => {
    const t = createFakeTransport({
      embeddingCatalog: async () => cat(2, false, false),
      embeddingStatus: async () => {
        throw appErr("daemon_error", "no status");
      },
    });
    renderSearch(t);
    const kwBtn = await screen.findByRole("button", { name: /^只用关键词/ });
    expect(kwBtn).toHaveAttribute("aria-pressed", "false");
    expect(screen.queryByText(/没有读到计算进度/)).not.toBeNull();
    const nav = screen.getByRole("navigation", { name: "设置分区" });
    expect(within(nav).getByRole("button", { name: /语义搜索/ })).toHaveTextContent("没有读到");
  });

  it("Item 4a: new-provider draft never collides with an existing profile named __new__", async () => {
    const t = createFakeTransport({
      embeddingCatalog: async () =>
        makeEmbeddingCatalog({ remotes: [makeRemoteProfile({ profile: "__new__" })] }),
    });
    const user = renderSearch(t);
    await user.click(await screen.findByRole("button", { name: "添加…" }));
    await user.type(screen.getByLabelText(/接口地址/), "https://new.example.org");
    await user.click(screen.getByRole("button", { name: "语义搜索" }));

    await user.click(screen.getByRole("button", { name: "编辑" }));
    const editInput = screen.getByLabelText(/接口地址/) as HTMLInputElement;
    expect(editInput.value).toBe(remoteInUse.base_url);
    await user.clear(editInput);
    await user.type(editInput, "https://existing-new-profile.example.org");
    await user.click(screen.getByRole("button", { name: "语义搜索" }));

    await user.click(screen.getByRole("button", { name: "添加…" }));
    expect((screen.getByLabelText(/接口地址/) as HTMLInputElement).value).toBe(
      "https://new.example.org",
    );
  });

  it("Item 4b: clicking 上一步 from 选择发什么 preserves existing unsaved draft for that profile", async () => {
    const t = createFakeTransport({
      embeddingCatalog: async () => makeEmbeddingCatalog({ remotes: [makeRemoteProfile()] }),
    });
    const user = renderSearch(t);
    await user.click(await screen.findByRole("button", { name: "编辑" }));
    await user.clear(screen.getByLabelText(/接口地址/));
    await user.type(screen.getByLabelText(/接口地址/), "https://draft.example.org");
    await user.click(screen.getByRole("button", { name: "语义搜索" }));

    await user.click(screen.getByRole("button", { name: "选择发什么…" }));
    await user.click(await screen.findByRole("button", { name: "上一步" }));
    expect((screen.getByLabelText(/接口地址/) as HTMLInputElement).value).toBe(
      "https://draft.example.org",
    );
  });

  it("Item 5: remote_state_unknown shows exact warning on grant and off_error explanation on revoke", async () => {
    const unconsentedRemote = makeRemoteProfile({ in_use: false, consented: false });
    const t = createFakeTransport({
      embeddingCatalog: async () =>
        makeEmbeddingCatalog({
          config: offConfig,
          models: [],
          remotes: [unconsentedRemote],
          consent: null,
          consent_revision: 1,
        }),
      embeddingStatus: async () => offStatus,
      grantRemoteConsent: async () => {
        throw appErr(
          "daemon_error",
          "没能确认后台服务现在有没有在用这个在线供应商。",
          "remote_state_unknown",
        );
      },
    });
    const user = renderSearch(t);
    await user.click(await screen.findByRole("button", { name: "选择发什么…" }));
    const checkbox = await screen.findByRole("checkbox", { name: /示例项目甲/ });
    await user.click(checkbox);
    await user.click(screen.getByRole("button", { name: "下一步" }));
    await screen.findByText(/发出去的内容收不回来/);
    const hostInput = screen.getByLabelText(/输入/);
    await user.type(hostInput, unconsentedRemote.host);
    await user.click(screen.getByRole("button", { name: "同意发送…" }));

    expect(
      await screen.findByText(
        "没能确认后台服务现在有没有在用这个供应商，没有提交同意，可以刷新后再试。",
      ),
    ).toBeInTheDocument();

    // Revoke with off_error = remote_state_unknown uses existing off_error formatting.
    const revokeNotice = formatRevokeConsentNotice({
      revoked: true,
      revision: 2,
      turned_off: false,
      daemon: null,
      off_error: appErr(
        "daemon_error",
        "没能确认后台服务现在有没有在用这个在线供应商。",
        "remote_state_unknown",
      ),
    });
    expect(revokeNotice.severity).toBe("warning");
    expect(revokeNotice.message).toContain("已撤销外发同意，但没能确认已停用在线供应商");
    expect(revokeNotice.message).toContain("没能确认后台服务现在有没有在用这个在线供应商。");
  });

  it("Round 3 item 1: consent gone but daemon still reports consented never claims sending or stopped", async () => {
    const t = createFakeTransport({
      embeddingCatalog: async () => cat(2, false, true),
      embeddingConsentSummary: async () => ({ consent: null, consent_revision: 2 }),
      embeddingStatus: async () => remoteActiveStatus,
    });
    renderSearch(t);
    expect(
      await screen.findByText(/后台服务仍按已同意的状态运行，没能确认已停止发送/),
    ).toBeInTheDocument();
    expect(screen.getByText(/后台服务的状态还没有跟上，没能确认已停止发送/)).toBeInTheDocument();
    expect(screen.queryByText(/不会发出任何内容/)).toBeNull();
    expect(screen.queryByText(/仍在发送/)).toBeNull();
    expect(screen.getByRole("button", { name: "停用向量" })).toBeEnabled();
  });

  it("Round 3 item 1: an empty provider list does not claim nothing is sent while the daemon runs one", async () => {
    const t = createFakeTransport({
      embeddingCatalog: async () =>
        makeEmbeddingCatalog({ config: offConfig, models: [], remotes: [], consent: null }),
      embeddingConsentSummary: async () => ({ consent: null, consent_revision: 1 }),
      embeddingStatus: async () => remoteActiveStatus,
    });
    renderSearch(t);
    expect(await screen.findByText("没有配置在线供应商")).toBeInTheDocument();
    expect(screen.queryByText(/不会发出任何内容/)).toBeNull();
  });

  it("Round 3 item 2: a cached consent is not shown as current once both reads fail (list never read)", async () => {
    let fail = false;
    const t = createFakeTransport({
      embeddingCatalog: async () => {
        throw appErr("daemon_error", "列表错误");
      },
      embeddingConsentSummary: async () => {
        if (fail) throw appErr("daemon_error", "概要错误");
        return { consent: baseConsent, consent_revision: 1 };
      },
      embeddingStatus: async () => remoteActiveStatus,
    });
    const user = renderSearch(t);
    await screen.findByText(/仍然同意向/);
    fail = true;
    await act(async () => {
      window.dispatchEvent(new Event("focus"));
    });
    await screen.findByText(/外发同意状态：没有读到/);
    expect(screen.queryByText(/仍然同意向/)).toBeNull();
    await user.click(screen.getByRole("button", { name: "撤销同意" }));
    expect(t.revokeRemoteConsent).toHaveBeenCalled();
  });

  it("Round 3 item 2: with a cached list, both reads failing shows consent as unknown on the row", async () => {
    let fail = false;
    const t = createFakeTransport({
      embeddingCatalog: async () => {
        if (fail) throw appErr("daemon_error", "列表错误");
        return cat(1, true, true);
      },
      embeddingConsentSummary: async () => {
        if (fail) throw appErr("daemon_error", "概要错误");
        return { consent: baseConsent, consent_revision: 1 };
      },
      embeddingStatus: async () => remoteActiveStatus,
    });
    renderSearch(t);
    await screen.findByText("使用中");
    fail = true;
    await act(async () => {
      window.dispatchEvent(new Event("focus"));
    });
    await screen.findByText("已选用，但没有读到现有的外发同意");
    expect(screen.getByText(/外发同意状态：没有读到/)).toBeInTheDocument();
    expect(screen.queryByText(/还没有同意发送/)).toBeNull();
    expect(screen.queryByText(/没有与.*相符的外发同意/)).toBeNull();
    expect(screen.queryByRole("button", { name: "选择发什么…" })).toBeNull();
    expect(screen.getAllByRole("button", { name: "撤销同意" })).toHaveLength(1);
  });

  it("Round 3 suggestion: a failed summary adds no unknown row when the list confirms no consent or the revocation was confirmed", async () => {
    const t1 = createFakeTransport({
      embeddingCatalog: async () => cat(1, false, false),
      embeddingConsentSummary: async () => {
        throw appErr("daemon_error", "概要错误");
      },
      embeddingStatus: async () => offStatus,
    });
    const { unmount } = render(
      <App
        transport={t1}
        initialOptions={{ initialPage: "settings", initialSettingsSection: "search" }}
      />,
    );
    await screen.findByText(/已保存配置，还没有同意发送/);
    expect(screen.queryByText(/外发同意状态：没有读到/)).toBeNull();
    unmount();

    let revoked = false;
    let failedReads = 0;
    const t2 = createFakeTransport({
      embeddingCatalog: async () => {
        if (revoked) throw appErr("daemon_error", "列表错误");
        return cat(1, true, true);
      },
      embeddingConsentSummary: async () => {
        if (revoked) {
          failedReads += 1;
          throw appErr("daemon_error", "概要错误");
        }
        return { consent: baseConsent, consent_revision: 1 };
      },
      embeddingStatus: async () => (revoked ? offStatus : remoteActiveStatus),
      revokeRemoteConsent: async () => {
        revoked = true;
        return {
          revoked: true,
          revision: 2,
          turned_off: true,
          daemon: "reloaded",
          off_error: null,
        };
      },
    });
    const user = renderSearch(t2);
    await user.click(await screen.findByRole("button", { name: "撤销同意" }));
    await screen.findByText(/已保存配置，还没有同意发送/);
    await waitFor(() => expect(failedReads).toBeGreaterThan(0));
    expect(screen.queryByText(/外发同意状态：没有读到/)).toBeNull();
    expect(screen.queryByText(/仍然同意向/)).toBeNull();
  });

  it("Round 3 suggestion: a second name for the selected spec is not reported as stopped, and step 3 names the one it stops", async () => {
    const twin = { ...remoteInUse, profile: "twin", in_use: false };
    const build = (yes: boolean) =>
      makeEmbeddingCatalog({
        config: remoteConfig,
        models: [],
        remotes: [
          { ...remoteInUse, in_use: true, consented: yes },
          { ...twin, consented: yes },
        ],
        consent: yes ? baseConsent : null,
        consent_revision: 1,
      });
    const { unmount } = render(
      <App
        transport={createFakeTransport({
          embeddingCatalog: async () => build(true),
          embeddingConsentSummary: async () => ({ consent: baseConsent, consent_revision: 1 }),
          embeddingStatus: async () => remoteActiveStatus,
        })}
        initialOptions={{ initialPage: "settings", initialSettingsSection: "search" }}
      />,
    );
    await screen.findByText(/是同一份配置，外发同意也是同一份/);
    expect(screen.queryByText(/配置已停用/)).toBeNull();
    unmount();

    const user = renderSearch(
      createFakeTransport({
        embeddingCatalog: async () => build(false),
        embeddingConsentSummary: async () => ({ consent: null, consent_revision: 1 }),
        embeddingStatus: async () => ({
          ...remoteActiveStatus,
          state: { state: "awaiting_consent" },
          remote: { ...remoteActiveStatus.remote!, consented: false },
        }),
      }),
    );
    const buttons = await screen.findAllByRole("button", { name: "选择发什么…" });
    await user.click(buttons[1]!);
    await user.click(await screen.findByRole("checkbox", { name: /示例项目甲/ }));
    await user.click(screen.getByRole("button", { name: "下一步" }));
    expect(await screen.findByText(/和它是同一份配置：同意时会先停用/)).toBeInTheDocument();
  });

  it("Round 4 suggestion: after a revoke that could not stop the provider, nothing claims it stopped before the daemon answers", async () => {
    let revoked = false;
    const t = createFakeTransport({
      embeddingCatalog: async () => cat(revoked ? 2 : 1, !revoked, true),
      embeddingConsentSummary: async () => ({
        consent: revoked ? null : baseConsent,
        consent_revision: revoked ? 2 : 1,
      }),
      embeddingStatus: () => (revoked ? new Promise(() => {}) : Promise.resolve(remoteActiveStatus)),
      revokeRemoteConsent: async () => {
        revoked = true;
        return {
          revoked: true,
          revision: 2,
          turned_off: false,
          daemon: null,
          off_error: appErr("daemon_error", "写入失败", "config_write_failed"),
        };
      },
    });
    const user = renderSearch(t);
    await user.click(await screen.findByRole("button", { name: "撤销同意" }));
    await screen.findByText("已选用，但还没有同意发送");
    expect(screen.queryByText(/不会发出任何内容/)).toBeNull();
  });

  it("Round 4 suggestion: an empty provider list stays neutral while config and runtime disagree", async () => {
    const t = createFakeTransport({
      embeddingCatalog: async () =>
        makeEmbeddingCatalog({ config: offConfig, models: [], remotes: [], consent: null }),
      embeddingConsentSummary: async () => ({ consent: null, consent_revision: 1 }),
      embeddingStatus: async () => makeEmbeddingStatus({ remote: null }),
    });
    renderSearch(t);
    await screen.findByText(/配置已停用，但后台服务还在运行/);
    expect(screen.getByText("没有配置在线供应商")).toBeInTheDocument();
    expect(screen.queryByText(/不会发出任何内容/)).toBeNull();
  });
});
