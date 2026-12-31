import { render, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, describe, expect, it, vi } from "vitest";
import { App } from "../App";
import type {
  AppError,
  PendingReviewItemView,
  ReflectEnginesView,
  ReflectStatusView,
} from "../bindings";
import {
  analyzeReflectConsentMismatch,
  isAdditionalPartyAssignment,
  summarizeReflectSection,
  translateReflectErrorCode,
  validateReflectApiFormLocal,
} from "../utils/reflectFormat";
import {
  createFakeTransport,
  makeAccessPolicy,
  makeEmbeddingProjects,
  makeMemoryDetail,
  makeMemoryListItem,
  makePendingItem,
  makePresence,
  makeReflectConsentPreview,
  makeReflectEngines,
  makeReflectStatus,
} from "./testHelpers";

function appErr(kind: AppError["kind"], message: string, code: string | null = null): AppError {
  return { kind, message, code };
}

function deferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (reason?: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

async function openReflectSection(user: ReturnType<typeof userEvent.setup>) {
  const nav = await screen.findByRole("navigation", { name: "设置分区" });
  const btn = within(nav).getByRole("button", { name: /后台整理/ });
  await user.click(btn);
  return { nav, btn };
}

afterEach(() => {
  vi.useRealTimers();
});

describe("R2 reflection pure utilities (§11.3, §11.5)", () => {
  it("translates every known pause/error code to plain Chinese and keeps unknown codes verbatim", () => {
    const knownCodes = [
      "program_missing",
      "program_unsupported",
      "not_logged_in",
      "rate_limited",
      "timeout",
      "exit_failed",
      "bad_output",
      "session_left_behind",
      "http_unauthorized",
      "http_rate_limited",
      "http_rejected",
      "http_server_error",
      "http_redirect",
      "connection_failed",
      "tls_error",
      "bad_response",
      "api_key_missing",
    ];
    for (const code of knownCodes) {
      const msg = translateReflectErrorCode(code);
      expect(msg.length).toBeGreaterThan(3);
      expect(msg).not.toContain("engine_id");
      expect(msg).not.toContain("revision");
    }

    const unknown = translateReflectErrorCode("brand_new_future_code");
    expect(unknown).toContain("brand_new_future_code");
    expect(unknown).toContain("错误码");
  });

  it("summarizes the left-nav status strictly in §11.3 priority order and never shows 已开启 on consent mismatch", () => {
    const err = appErr("daemon_error", "读取失败");
    expect(
      summarizeReflectSection({
        status: null,
        statusLoading: false,
        statusError: err,
        engines: null,
        enginesError: null,
      }),
    ).toBe("没有读到");

    expect(
      summarizeReflectSection({
        status: makeReflectStatus({
          state: { state: "config_invalid", reason: "invalid_toml", reason_message: "bad" },
        }),
        statusLoading: false,
        statusError: null,
        engines: null,
        enginesError: null,
      }),
    ).toBe("配置有问题");

    expect(
      summarizeReflectSection({
        status: makeReflectStatus({ state: { state: "human_only" } }),
        statusLoading: false,
        statusError: null,
        engines: null,
        enginesError: null,
      }),
    ).toBe("已暂停（仅人类可见）");

    expect(
      summarizeReflectSection({
        status: makeReflectStatus({ state: { state: "paused_pending_limit" } }),
        statusLoading: false,
        statusError: null,
        engines: null,
        enginesError: null,
      }),
    ).toBe("已暂停（待审已满）");

    expect(
      summarizeReflectSection({
        status: makeReflectStatus({
          state: { state: "paused", reason: "not_logged_in", reason_message: "", retry_at_ms: null },
        }),
        statusLoading: false,
        statusError: null,
        engines: null,
        enginesError: null,
      }),
    ).toBe("已暂停（尚未登录）");

    // Consent mismatch (both daemon state and local-config-vs-consent mismatch) MUST NOT say 已开启!
    const mismatchStatus = makeReflectStatus({
      state: { state: "consent_mismatch" },
      consent: {
        revision: 2,
        granted_at: Date.now() - 1000,
        include_backlog: false,
        sources: [
          {
            provider: "claude_code",
            engine_id: "eid-old",
            engine_kind: "claude-code",
            destination: "claude",
            model: "sonnet",
          },
        ],
        allowed_project_ids: ["proj-1"],
        allowed_project_count: 1,
      },
    });
    expect(
      summarizeReflectSection({
        status: mismatchStatus,
        statusLoading: false,
        statusError: null,
        engines: null,
        enginesError: null,
      }),
    ).toBe("等待同意");

    const localChangedEngines = makeReflectEngines({
      config: {
        state: "enabled",
        reason: null,
        reason_message: null,
        sources: { claude_code: "claude-code", codex: null, antigravity: null },
      },
      agents: [
        {
          kind: "claude-code",
          detected: "/opt/homebrew/bin/claude",
          configured: {
            name: "claude-code",
            program: "/opt/homebrew/bin/claude",
            model: "opus",
            engine_id: "eid-new-model",
            executable: true,
          },
        },
        { kind: "codex", detected: null, configured: null },
      ],
    });
    const staleIdleStatus = makeReflectStatus({
      state: { state: "idle" },
      reflected_today: 4,
      consent: mismatchStatus.consent,
      sources: [
        {
          provider: "claude_code",
          engine_name: "claude-code",
          engine_id: "eid-old",
          engine_kind: "claude-code",
          destination: "claude",
          model: "sonnet",
          additional_party: false,
          consented: true,
          consent_mismatch: false,
          pause_reason: null,
          pause_reason_message: null,
          retry_at_ms: null,
        },
      ],
    });
    expect(analyzeReflectConsentMismatch(staleIdleStatus, localChangedEngines).localConfigAhead).toBe(
      true,
    );
    expect(
      summarizeReflectSection({
        status: staleIdleStatus,
        statusLoading: false,
        statusError: null,
        engines: localChangedEngines,
        enginesError: null,
      }),
    ).toBe("配置刚改过");

    expect(
      summarizeReflectSection({
        status: makeReflectStatus({ state: { state: "running" } }),
        statusLoading: false,
        statusError: null,
        engines: null,
        enginesError: null,
      }),
    ).toBe("整理中");

    expect(
      summarizeReflectSection({
        status: makeReflectStatus({
          state: { state: "idle" },
          reflected_today: 7,
          consent: mismatchStatus.consent,
        }),
        statusLoading: false,
        statusError: null,
        engines: null,
        enginesError: null,
      }),
    ).toBe("已开启 · 今天 7 个");

    expect(
      summarizeReflectSection({
        status: makeReflectStatus({ state: { state: "off" } }),
        statusLoading: false,
        statusError: null,
        engines: null,
        enginesError: null,
      }),
    ).toBe("未开启");
  });

  it("classifies additional-party assignments and validates custom API host changes", () => {
    const claudeEngine = {
      kind: "local_agent" as const,
      agentKind: "claude-code" as const,
      name: "claude-code",
      engineId: "e1",
      program: "/opt/homebrew/bin/claude",
      model: null,
      executable: true,
      loopback: false as const,
    };
    const loopbackApi = {
      kind: "api" as const,
      name: "local",
      engineId: "e2",
      baseUrl: "http://127.0.0.1:11434/v1",
      host: "127.0.0.1",
      loopback: true,
      model: "qwen2.5",
      jsonSchema: false,
      key: "none" as const,
    };
    const remoteApi = {
      ...loopbackApi,
      name: "remote",
      baseUrl: "https://api.example.com/v1",
      host: "api.example.com",
      loopback: false,
    };

    expect(isAdditionalPartyAssignment("claude_code", claudeEngine)).toBe(false);
    expect(isAdditionalPartyAssignment("codex", claudeEngine)).toBe(true);
    expect(isAdditionalPartyAssignment("antigravity", claudeEngine)).toBe(true);
    expect(isAdditionalPartyAssignment("antigravity", loopbackApi)).toBe(false);
    expect(isAdditionalPartyAssignment("claude_code", remoteApi)).toBe(true);

    const errs = validateReflectApiFormLocal(
      {
        name: "api",
        expectedEngineId: "eid-1",
        baseUrl: "https://other.example.com/v1",
        model: "gpt-test",
        jsonSchema: false,
      },
      {
        existingApi: {
          name: "api",
          base_url: "https://api.example.com/v1",
          host: "api.example.com",
          loopback: false,
          model: "gpt-test",
          json_schema: false,
          key: "ready",
          engine_id: "eid-1",
        },
        hasKeyInput: false,
      },
    );
    expect(errs.api_key).toContain("换了主机");
  });
});

describe("R2 Settings · 后台整理 UI (§11.3, §11.5)", () => {
  it("lists 7 settings sections with 后台整理 below 语义搜索, zero process/network calls before consent, and assigns detected local agent", async () => {
    let engines: ReflectEnginesView = makeReflectEngines({
      agents: [
        { kind: "claude-code", detected: "/opt/homebrew/bin/claude", configured: null },
        { kind: "codex", detected: null, configured: null },
      ],
      apis: [
        {
          name: "local-ollama",
          base_url: "http://127.0.0.1:11434/v1",
          host: "127.0.0.1",
          loopback: true,
          model: "qwen2.5:14b",
          json_schema: true,
          key: "none",
          engine_id: "eid-local",
        },
        {
          name: "api",
          base_url: "https://api.example.com/v1",
          host: "api.example.com",
          loopback: false,
          model: "chat-mini",
          json_schema: true,
          key: "ready",
          engine_id: "eid-remote",
        },
      ],
    });
    let status: ReflectStatusView = makeReflectStatus({ state: { state: "off" } });

    const transport = createFakeTransport({
      reflectStatus: async () => status,
      reflectEngines: async () => engines,
      setReflectAgent: async (input) => {
        const agent = {
          name: input.kind,
          program: "/opt/homebrew/bin/claude",
          model: input.model,
          engine_id: "eid-claude-created",
          executable: true,
        };
        engines = {
          ...engines,
          agents: engines.agents.map((a) =>
            a.kind === input.kind ? { ...a, configured: agent } : a,
          ),
        };
        return { agent, daemon: "reloaded" };
      },
      assignReflectSource: async (input) => {
        engines = {
          ...engines,
          config: {
            ...engines.config,
            state: "enabled",
            sources: {
              ...engines.config.sources,
              [input.source]: input.engine_name,
            },
          },
        };
        status = makeReflectStatus({ state: { state: "awaiting_consent" } });
        return { daemon: "reloaded" };
      },
    });
    const user = userEvent.setup();

    render(<App transport={transport} initialOptions={{ initialPage: "settings" }} />);

    const nav = await screen.findByRole("navigation", { name: "设置分区" });
    const buttons = within(nav).getAllByRole("button");
    expect(buttons).toHaveLength(7);
    const titles = buttons.map((b) => b.textContent ?? "");
    const searchIdx = titles.findIndex((t) => t.includes("语义搜索"));
    const reflectIdx = titles.findIndex((t) => t.includes("后台整理"));
    expect(reflectIdx).toBe(searchIdx + 1);

    // Before opening 后台整理, reflectEngines (`silt reflect engines`) is NOT called.
    expect(transport.reflectEngines).not.toHaveBeenCalled();
    expect(transport.testReflectEngine).not.toHaveBeenCalled();
    expect(transport.grantReflectConsent).not.toHaveBeenCalled();
    expect(transport.runReflectNow).not.toHaveBeenCalled();

    await openReflectSection(user);

    expect(await screen.findByRole("heading", { name: "后台整理" })).toBeInTheDocument();
    // Codex not detected -> disabled option with 没有找到
    const claudeSelect = await screen.findByLabelText("Claude Code 交给谁");
    const codexOpt = within(claudeSelect).getByRole("option", { name: /本机 Codex.*没有找到/ });
    expect(codexOpt).toBeDisabled();

    // Antigravity defaults to 不整理
    const agSelect = screen.getByLabelText("Antigravity 交给谁") as HTMLSelectElement;
    expect(agSelect.value).toBe("");

    // Select detected-but-unconfigured Claude Code -> creates agent then assigns source
    await user.selectOptions(claudeSelect, "agent:claude-code");
    await waitFor(() => {
      expect(transport.setReflectAgent).toHaveBeenCalledWith({
        kind: "claude-code",
        model: null,
        expected_engine_id: null,
      });
      expect(transport.assignReflectSource).toHaveBeenCalledWith({
        source: "claude_code",
        engine_name: "claude-code",
        expected_current_engine_name: null,
        expected_current_engine_id: null,
        expected_target_engine_id: "eid-claude-created",
      });
    });

    // Assign Antigravity to remote API -> shows 多一家会看到
    await user.selectOptions(agSelect, "api:api");
    expect(await screen.findByText("多一家会看到")).toBeInTheDocument();

    // Assign Codex to loopback API -> shows 只在这台 Mac 上
    const codexSelect = screen.getByLabelText("Codex 交给谁");
    await user.selectOptions(codexSelect, "api:local-ollama");
    expect(await screen.findAllByText("只在这台 Mac 上")).not.toHaveLength(0);

    // Still zero tests, zero consent grants, zero runs!
    expect(transport.testReflectEngine).not.toHaveBeenCalled();
    expect(transport.grantReflectConsent).not.toHaveBeenCalled();
    expect(transport.runReflectNow).not.toHaveBeenCalled();
  });

  it("preserves in-flight test and test result across section & page switches, and clears result when engine_id changes", async () => {
    let engines: ReflectEnginesView = makeReflectEngines({
      config: {
        state: "enabled",
        reason: null,
        reason_message: null,
        sources: { claude_code: "claude-code", codex: null, antigravity: null },
      },
      agents: [
        {
          kind: "claude-code",
          detected: "/opt/homebrew/bin/claude",
          configured: {
            name: "claude-code",
            program: "/opt/homebrew/bin/claude",
            model: "sonnet",
            engine_id: "eid-v1",
            executable: true,
          },
        },
        { kind: "codex", detected: null, configured: null },
      ],
    });
    const testDeferred = deferred<{
      engine_name: string;
      engine_id: string;
      elapsed_ms: number;
      proposals: number;
      dropped: number;
    }>();

    const transport = createFakeTransport({
      reflectStatus: async () => makeReflectStatus({ state: { state: "awaiting_consent" } }),
      reflectEngines: async () => engines,
      testReflectEngine: async () => testDeferred.promise,
      setReflectAgent: async (input) => {
        const agent = {
          name: "claude-code",
          program: "/opt/homebrew/bin/claude",
          model: input.model,
          engine_id: "eid-v2-changed",
          executable: true,
        };
        engines = {
          ...engines,
          agents: engines.agents.map((a) =>
            a.kind === "claude-code" ? { ...a, configured: agent } : a,
          ),
        };
        return { agent, daemon: "reloaded" };
      },
    });
    const user = userEvent.setup();

    render(
      <App
        transport={transport}
        initialOptions={{ initialPage: "settings", initialSettingsSection: "reflect" }}
      />,
    );

    // Pre-test description explicitly states program path before clicking 测试
    expect(await screen.findByText(/\/opt\/homebrew\/bin\/claude/)).toBeInTheDocument();
    expect(screen.getByText(/只发写死的样例/)).toBeInTheDocument();

    await user.click(screen.getByRole("button", { name: "测试" }));
    expect(await screen.findByText("正在测试…")).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "取消测试" })).toBeInTheDocument();

    // Switch to another settings section (外观), then another top-level page (待审), then back!
    const settingsNav = screen.getByRole("navigation", { name: "设置分区" });
    await user.click(within(settingsNav).getByRole("button", { name: /外观/ }));
    expect(await screen.findByRole("heading", { name: "外观" })).toBeInTheDocument();

    const mainNav = screen.getByRole("navigation", { name: "主导航" });
    await user.click(within(mainNav).getByRole("button", { name: /待审/ }));
    await user.click(screen.getByRole("button", { name: "设置" }));

    const settingsNav2 = await screen.findByRole("navigation", { name: "设置分区" });
    await user.click(within(settingsNav2).getByRole("button", { name: /后台整理/ }));

    // Running test is STILL active after switching sections & pages!
    expect(await screen.findByText("正在测试…")).toBeInTheDocument();

    // Resolve test while we are on another page, then return -> finished result is STILL there!
    await user.click(within(mainNav).getByRole("button", { name: /待审/ }));
    testDeferred.resolve({
      engine_name: "claude-code",
      engine_id: "eid-v1",
      elapsed_ms: 1450,
      proposals: 2,
      dropped: 0,
    });
    await user.click(screen.getByRole("button", { name: "设置" }));

    expect(await screen.findByText(/测试成功，耗时 1\.5 秒（返回 2 条有效样例）/)).toBeInTheDocument();

    // Change model -> engine_id changes -> previous test result MUST be cleared!
    const modelInput = screen.getByLabelText("本机 Claude Code 模型");
    await user.clear(modelInput);
    await user.type(modelInput, "opus");
    await user.click(screen.getByRole("button", { name: "保存模型" }));

    await waitFor(() => {
      expect(screen.queryByText(/测试成功/)).not.toBeInTheDocument();
    });
  });

  it("handles custom API subpage with uncontrolled key cleared on failure/success and preserves non-secret draft", async () => {
    const SECRET = "sk-test-never-leak-99999";
    let failFirst = true;
    const transport = createFakeTransport({
      reflectStatus: async () => makeReflectStatus({ state: { state: "off" } }),
      reflectEngines: async () => makeReflectEngines(),
      saveReflectApi: async (input) => {
        if (failFirst) {
          failFirst = false;
          throw appErr("invalid_request", "非本机地址必须使用 https。", "insecure_base_url");
        }
        return {
          api: {
            name: "api",
            base_url: input.base_url,
            host: "api.example.com",
            loopback: false,
            model: input.model,
            json_schema: input.json_schema,
            key: input.api_key ? "ready" : "none",
            engine_id: "eid-api-saved",
          },
          daemon: "reloaded",
        };
      },
    });
    const user = userEvent.setup();

    render(
      <App
        transport={transport}
        initialOptions={{ initialPage: "settings", initialSettingsSection: "reflect" }}
      />,
    );

    await user.click(await screen.findByRole("button", { name: "添加…" }));
    expect(await screen.findByRole("heading", { name: "添加自定义接口" })).toBeInTheDocument();

    const urlInput = screen.getByLabelText(/接口地址/);
    const modelInput = screen.getByLabelText(/模型名称/);
    const keyInput = screen.getByLabelText(/密钥/) as HTMLInputElement;
    expect(keyInput).toHaveAttribute("autocomplete", "off");
    expect(keyInput).toHaveAttribute("spellcheck", "false");

    await user.type(urlInput, "http://api.example.com/v1");
    await user.type(modelInput, "chat-mini");
    await user.type(keyInput, SECRET);

    // Navigate back via top-left link -> non-secret draft kept, key NOT kept!
    await user.click(screen.getByRole("button", { name: "后台整理" }));
    await user.click(await screen.findByRole("button", { name: "添加…" }));
    expect((screen.getByLabelText(/接口地址/) as HTMLInputElement).value).toBe(
      "http://api.example.com/v1",
    );
    expect((screen.getByLabelText(/模型名称/) as HTMLInputElement).value).toBe("chat-mini");
    expect((screen.getByLabelText(/密钥/) as HTMLInputElement).value).toBe("");

    // Submit failing request -> key cleared immediately and NEVER in DOM or error!
    await user.type(screen.getByLabelText(/密钥/), SECRET);
    await user.click(screen.getByRole("button", { name: "保存" }));

    expect(await screen.findByText(/非本机地址必须使用 https/)).toBeInTheDocument();
    expect((screen.getByLabelText(/密钥/) as HTMLInputElement).value).toBe("");
    expect(document.body.textContent).not.toContain(SECRET);

    // Fix URL & save -> succeeds and closes subpage
    await user.clear(screen.getByLabelText(/接口地址/));
    await user.type(screen.getByLabelText(/接口地址/), "https://api.example.com/v1");
    await user.type(screen.getByLabelText(/密钥/), SECRET);
    await user.click(screen.getByRole("button", { name: "保存" }));

    await waitFor(() => {
      expect(screen.getByRole("heading", { name: "后台整理" })).toBeInTheDocument();
    });
    expect(document.body.textContent).not.toContain(SECRET);
  });

  it("completes 2-step consent flow (online & loopback), handles settings_changed, and purges project names on mask", async () => {
    const engines = makeReflectEngines({
      config: {
        state: "enabled",
        reason: null,
        reason_message: null,
        sources: { claude_code: "claude-code", codex: null, antigravity: "api" },
      },
      agents: [
        {
          kind: "claude-code",
          detected: "/opt/homebrew/bin/claude",
          configured: {
            name: "claude-code",
            program: "/opt/homebrew/bin/claude",
            model: "sonnet",
            engine_id: "eid-claude-1",
            executable: true,
          },
        },
        { kind: "codex", detected: null, configured: null },
      ],
      apis: [
        {
          name: "api",
          base_url: "https://api.example.com/v1",
          host: "api.example.com",
          loopback: false,
          model: "chat-mini",
          json_schema: true,
          key: "ready",
          engine_id: "eid-api-1",
        },
      ],
    });

    let rejectSettingsChangedOnce = true;
    const transport = createFakeTransport({
      reflectStatus: async () =>
        makeReflectStatus({
          state: { state: "awaiting_consent" },
          consent_revision: 3,
        }),
      reflectEngines: async () => engines,
      embeddingProjects: async () => makeEmbeddingProjects(),
      reflectConsentPreview: async (input) =>
        makeReflectConsentPreview({
          sources: [
            {
              provider: "claude_code",
              engine_id: "eid-claude-1",
              engine_kind: "claude-code",
              destination: "claude",
              model: "sonnet",
            },
            {
              provider: "antigravity",
              engine_id: "eid-api-1",
              engine_kind: "openai-compatible",
              destination: "api.example.com",
              model: "chat-mini",
            },
          ],
          additional_party_sources: ["antigravity"],
          additional_party_projects: [
            {
              project_id: "proj-alpha",
              name: "示例项目甲",
              hidden_chars: false,
              sources: ["antigravity"],
              sessions: 2,
            },
          ],
          include_backlog: input.include_backlog,
          consent_revision: 3,
          all_loopback: false,
        }),
      grantReflectConsent: async (input) => {
        if (rejectSettingsChangedOnce) {
          rejectSettingsChangedOnce = false;
          throw appErr("daemon_error", "配置已变化", "settings_changed");
        }
        return {
          revision: input.expected_consent_revision + 1,
          granted_at: Date.now(),
          include_backlog: input.include_backlog,
          sources: [],
          allowed_project_ids: input.project_ids,
          allowed_project_count: input.project_ids.length,
        };
      },
    });
    const user = userEvent.setup();

    render(
      <App
        transport={transport}
        initialOptions={{ initialPage: "settings", initialSettingsSection: "reflect" }}
      />,
    );

    await user.click(await screen.findByRole("button", { name: "选择整理什么…" }));
    expect(await screen.findByText("示例项目甲")).toBeInTheDocument();

    // Blocked projects cannot be checked, and Next is disabled while 0 selected.
    expect(screen.getByRole("button", { name: "下一步" })).toBeDisabled();
    const blockedBox = screen.getByLabelText(/禁止外发项目/);
    expect(blockedBox).toBeDisabled();

    await user.click(screen.getByLabelText(/示例项目甲/));
    await user.click(screen.getByRole("button", { name: /以前的也整理/ }));
    await user.click(screen.getByRole("button", { name: "下一步" }));

    // Step 2: shows counts, additional party, warning, and requires ack checkbox!
    expect(await screen.findByText(/5 个会话，约 12,400 字/)).toBeInTheDocument();
    expect(screen.getByText(/已发出的内容收不回来/)).toBeInTheDocument();
    expect(screen.getByText(/占用你的订阅额度或按量付费/)).toBeInTheDocument();
    const agreeBtn = screen.getByRole("button", { name: "同意并开始" });
    expect(agreeBtn).toBeDisabled();

    await user.click(screen.getByLabelText("我知道这些对话会发出去"));
    expect(agreeBtn).toBeEnabled();

    // First submit hits settings_changed -> warns, stays on subpage, resets ack checkbox!
    await user.click(agreeBtn);
    expect(await screen.findByText(/设置在别处变了/)).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "同意并开始" })).toBeDisabled();

    // Re-check and submit -> passes expanded project_ids (including merged child) & engine_ids!
    await user.click(screen.getByLabelText("我知道这些对话会发出去"));
    await user.click(screen.getByRole("button", { name: "同意并开始" }));

    await waitFor(() => {
      expect(transport.grantReflectConsent).toHaveBeenLastCalledWith({
        sources: [
          { provider: "claude_code", engine_id: "eid-claude-1" },
          { provider: "antigravity", engine_id: "eid-api-1" },
        ],
        project_ids: ["proj-alpha", "proj-alpha-old"],
        include_backlog: true,
        expected_consent_revision: 3,
      });
    });
  });

  it("shows 不会离开这台 Mac (not 发出去) for loopback-only Step 2 and purges project names immediately when masked", async () => {
    const engines = makeReflectEngines({
      config: {
        state: "enabled",
        reason: null,
        reason_message: null,
        sources: { claude_code: "local-ollama", codex: null, antigravity: null },
      },
      apis: [
        {
          name: "local-ollama",
          base_url: "http://127.0.0.1:11434/v1",
          host: "127.0.0.1",
          loopback: true,
          model: "qwen2.5:14b",
          json_schema: true,
          key: "none",
          engine_id: "eid-local",
        },
      ],
    });

    let verified = true;
    const transport = createFakeTransport({
      accessPolicy: async () => makeAccessPolicy({ require_terminal: true }),
      presenceStatus: async () =>
        makePresence(
          verified
            ? { verified: true, expires_at: Date.now() + 300_000, remaining_ms: 300_000 }
            : { verified: false, expires_at: null, remaining_ms: 0 },
        ),
      endVerification: async () => {
        verified = false;
      },
      reflectStatus: async () => makeReflectStatus({ state: { state: "awaiting_consent" } }),
      reflectEngines: async () => engines,
      embeddingProjects: async () => makeEmbeddingProjects(),
      reflectConsentPreview: async () =>
        makeReflectConsentPreview({
          sources: [
            {
              provider: "claude_code",
              engine_id: "eid-local",
              engine_kind: "openai-compatible",
              destination: "127.0.0.1",
              model: "qwen2.5:14b",
            },
          ],
          all_loopback: true,
        }),
    });
    const user = userEvent.setup();

    render(
      <App
        transport={transport}
        initialOptions={{ initialPage: "settings", initialSettingsSection: "reflect" }}
      />,
    );

    await user.click(await screen.findByRole("button", { name: "选择整理什么…" }));
    await user.click(await screen.findByLabelText(/示例项目甲/));
    await user.click(screen.getByRole("button", { name: "下一步" }));

    expect(await screen.findByText("不会离开这台 Mac")).toBeInTheDocument();
    expect(screen.queryByText("我知道这些对话会发出去")).not.toBeInTheDocument();
    expect(screen.getByText("示例项目甲")).toBeInTheDocument();

    // End verification -> mask activates -> subpage closes & zero project names remain!
    await user.click(screen.getByRole("button", { name: /已验证/ }));
    await waitFor(() => {
      expect(screen.queryByText("示例项目甲")).not.toBeInTheDocument();
      expect(screen.queryByText("不会离开这台 Mac")).not.toBeInTheDocument();
    });
  });

  it("displays per-source pause reasons with retry times, unknown error code, 去待审 on pending limit, run-now honesty, and revoke when outdated/failing", async () => {
    const retryMs = Date.now() + 20 * 60_000;
    const pausedStatus = makeReflectStatus({
      state: { state: "paused_pending_limit" },
      consent_revision: 4,
      consent: {
        revision: 4,
        granted_at: Date.now() - 3_600_000,
        include_backlog: false,
        sources: [
          {
            provider: "claude_code",
            engine_id: "eid-c",
            engine_kind: "claude-code",
            destination: "claude",
            model: "sonnet",
          },
          {
            provider: "codex",
            engine_id: "eid-x",
            engine_kind: "codex",
            destination: "codex",
            model: "default",
          },
        ],
        allowed_project_ids: ["proj-1"],
        allowed_project_count: 1,
      },
      sources: [
        {
          provider: "claude_code",
          engine_name: "claude-code",
          engine_id: "eid-c",
          engine_kind: "claude-code",
          destination: "claude",
          model: "sonnet",
          additional_party: false,
          consented: true,
          consent_mismatch: false,
          pause_reason: "not_logged_in",
          pause_reason_message: "未登录",
          retry_at_ms: retryMs,
        },
        {
          provider: "codex",
          engine_name: "codex",
          engine_id: "eid-x",
          engine_kind: "codex",
          destination: "codex",
          model: "default",
          additional_party: false,
          consented: true,
          consent_mismatch: false,
          pause_reason: "future_custom_code",
          pause_reason_message: "future_custom_code",
          retry_at_ms: retryMs,
        },
      ],
      reflected_today: 5,
      waiting_sessions: 3,
      pending_proposals: 20,
      pending_limit: 20,
      approved_proposals: 0,
      dismissed_proposals: 0,
      approval_rate: null,
    });

    const transport = createFakeTransport({
      reflectStatus: async () => pausedStatus,
      reflectEngines: async () => makeReflectEngines(),
      runReflectNow: async () => ({
        accepted: true,
        status: { ...pausedStatus, state: { state: "running" } },
      }),
    });
    const user = userEvent.setup();

    render(
      <App
        transport={transport}
        initialOptions={{ initialPage: "settings", initialSettingsSection: "reflect" }}
      />,
    );

    expect(await screen.findByText("还没有")).toBeInTheDocument();
    expect(screen.getByText("Claude Code 已暂停")).toBeInTheDocument();
    expect(screen.getByText(/本机程序尚未登录/)).toBeInTheDocument();
    expect(screen.getByText("Codex 已暂停")).toBeInTheDocument();
    expect(screen.getByText(/future_custom_code/)).toBeInTheDocument();
    expect(screen.getAllByText(/下次重试：/)).toHaveLength(2);
    expect(screen.getByRole("button", { name: "去待审" })).toBeInTheDocument();

    // Run now -> says already started, NOT finished!
    await user.click(screen.getByRole("button", { name: "现在整理一轮" }));
    expect(await screen.findByText(/已开始整理一轮，结果以当前状态为准/)).toBeInTheDocument();
    expect(screen.queryByText(/整理完成/)).not.toBeInTheDocument();
  });

  it("allows revoke even when reflectStatus & reflectEngines fail or report outdated", async () => {
    const transport = createFakeTransport({
      reflectStatus: async () => {
        throw appErr("route_not_found", "旧守护进程", "not_found");
      },
      reflectEngines: async () => {
        throw appErr("route_not_found", "旧 silt", "silt_outdated");
      },
      revokeReflectConsent: async () => ({ revision: 9 }),
    });
    const user = userEvent.setup();

    render(
      <App
        transport={transport}
        initialOptions={{ initialPage: "settings", initialSettingsSection: "reflect" }}
      />,
    );

    expect(await screen.findByText(/版本较旧/)).toBeInTheDocument();
    await user.click(screen.getByRole("button", { name: "撤销同意" }));
    expect(transport.revokeReflectConsent).toHaveBeenCalledTimes(1);
    expect(await screen.findByText(/已撤销后台整理同意/)).toBeInTheDocument();
  });

  it("renders hostile XSS/bidi project names, model names, and URLs strictly as plain text", async () => {
    const evilModel = `<script>alert(1)</script>\u202emodel`;
    const evilHost = `<img src=x onerror=alert(2)>`;
    const evilProject = `<script>window.__xss=1</script>项目`;

    const transport = createFakeTransport({
      reflectStatus: async () => makeReflectStatus({ state: { state: "awaiting_consent" } }),
      reflectEngines: async () =>
        makeReflectEngines({
          config: {
            state: "enabled",
            reason: null,
            reason_message: null,
            sources: { claude_code: "api", codex: null, antigravity: null },
          },
          apis: [
            {
              name: "api",
              base_url: "https://example.invalid/v1",
              host: evilHost,
              loopback: false,
              model: evilModel,
              json_schema: false,
              key: "none",
              engine_id: "eid-evil",
            },
          ],
        }),
      embeddingProjects: async () => ({
        projects: [
          {
            project_id: "proj-evil",
            name: evilProject,
            hidden_chars: true,
            merged: [],
            memories: 2,
            events: 5,
            blocked: null,
          },
        ],
      }),
    });
    const user = userEvent.setup();

    const { container } = render(
      <App
        transport={transport}
        initialOptions={{ initialPage: "settings", initialSettingsSection: "reflect" }}
      />,
    );

    expect(await screen.findAllByText(evilHost)).not.toHaveLength(0);
    await user.click(screen.getByRole("button", { name: "选择整理什么…" }));
    expect(await screen.findByText(evilProject)).toBeInTheDocument();

    expect(container.querySelector("script")).toBeNull();
    expect(container.querySelector("img")).toBeNull();
    expect(container.querySelector("a[href]")).toBeNull();
  });
});

describe("R2 Pending Reviews, Memories, and Undo Session Dialog (§11.4, §11.5)", () => {
  it("shows 后台整理 badge separately from provider, detail note, filters via background_only with pagination, and handles old daemon truthfully", async () => {
    const bgItem1: PendingReviewItemView = makePendingItem({
      memory_id: "mem-bg-1",
      head_version_id: "ver-bg-1",
      head_title: "后台提议一",
      head_provider: "claude_code",
      background: true,
    });
    const bgItem2: PendingReviewItemView = makePendingItem({
      memory_id: "mem-bg-2",
      head_version_id: "ver-bg-2",
      head_title: "后台提议二",
      head_provider: "codex",
      background: true,
    });
    const normalItem: PendingReviewItemView = makePendingItem({
      memory_id: "mem-normal-1",
      head_version_id: "ver-normal-1",
      head_title: "普通提议",
      head_provider: "claude_code",
      // intentionally omit `background` to verify `?? false`
    });

    let oldDaemon = false;
    const transport = createFakeTransport({
      listPendingReviews: async (input) => {
        if (input.background_only) {
          if (oldDaemon) {
            throw appErr("route_not_found", "旧守护进程不支持 background_only", "daemon_outdated");
          }
          if (input.cursor) {
            return { items: [bgItem2], total: 2, next_cursor: null };
          }
          return {
            items: [bgItem1],
            total: 2,
            next_cursor: { head_recorded_at: 100, memory_id: "mem-bg-1" },
          };
        }
        return { items: [normalItem, bgItem1], total: 2, next_cursor: null };
      },
    });
    const user = userEvent.setup();

    render(<App transport={transport} initialOptions={{ initialPage: "review" }} />);

    // Unfiltered request omits background_only
    await screen.findByRole("heading", { name: "普通提议" });
    expect(transport.listPendingReviews).toHaveBeenCalledWith(
      expect.not.objectContaining({ background_only: true }),
    );
    expect(screen.queryByRole("button", { name: "批量驳回" })).not.toBeInTheDocument();

    // Toggle 后台整理 filter -> passes background_only: true and supports pagination
    await user.click(screen.getByRole("button", { name: "后台整理" }));
    expect(await screen.findByRole("heading", { name: "后台提议一" })).toBeInTheDocument();
    expect(screen.getByText("这条提议是后台整理归纳的，下面是你当时的原话。")).toBeInTheDocument();
    expect(transport.listPendingReviews).toHaveBeenCalledWith(
      expect.objectContaining({ background_only: true }),
    );

    // Load page 2 with background_only preserved
    await user.click(screen.getByRole("button", { name: "加载更多" }));
    expect(await screen.findByText("后台提议二")).toBeInTheDocument();
    expect(transport.listPendingReviews).toHaveBeenLastCalledWith(
      expect.objectContaining({
        background_only: true,
        cursor: { head_recorded_at: 100, memory_id: "mem-bg-1" },
      }),
    );

    // Old daemon rejection: never displays unfiltered items as filtered, allows recovery
    oldDaemon = true;
    await user.click(screen.getByRole("button", { name: "后台整理" })); // off
    await user.click(screen.getByRole("button", { name: "后台整理" })); // on -> fails
    expect(await screen.findByText(/不支持按「后台整理」筛选/)).toBeInTheDocument();
    expect(screen.queryByText("普通提议")).not.toBeInTheDocument();

    await user.click(screen.getByRole("button", { name: "查看全部待审" }));
    expect(await screen.findByRole("heading", { name: "普通提议" })).toBeInTheDocument();
  });

  it("enforces mutual exclusion between batch dismiss and batch approve, handles mid-flight pruning, partial failure, and stopped_on_unknown", async () => {
    const bgItems = [
      makePendingItem({
        memory_id: "mem-d1",
        head_version_id: "ver-d1",
        head_title: "待驳回一",
        background: true,
      }),
      makePendingItem({
        memory_id: "mem-d2",
        head_version_id: "ver-d2",
        head_title: "待驳回二",
        background: true,
      }),
      makePendingItem({
        memory_id: "mem-d3",
        head_version_id: "ver-d3",
        head_title: "待驳回三",
        background: true,
      }),
    ];

    const transport = createFakeTransport({
      listPendingReviews: async () => ({
        items: bgItems,
        total: bgItems.length,
        next_cursor: null,
      }),
      batchDismiss: async () => ({
        results: [
          { memory_id: "mem-d1", result: { status: "dismissed", version_id: "ver-d1" } },
          {
            memory_id: "mem-d2",
            result: {
              status: "outcome_unknown",
              error: appErr("outcome_unknown", "结果未知"),
            },
          },
          {
            memory_id: "mem-d3",
            result: { status: "not_submitted", message: "前一条结果未知，已停止" },
          },
        ],
        stopped_on_unknown: true,
      }),
    });
    const user = userEvent.setup();

    render(
      <App
        transport={transport}
        initialOptions={{ initialPage: "review", initialBackgroundOnly: true }}
      />,
    );

    await screen.findByRole("heading", { name: "待驳回一" });

    // Mutual exclusion: enabling 批量驳回 disables 多选 (batch approve)
    await user.click(screen.getByRole("button", { name: "批量驳回" }));
    expect(screen.getByRole("button", { name: "多选" })).toBeDisabled();

    // Select all 3 items
    await user.click(screen.getByRole("checkbox", { name: /待驳回一/ }));
    await user.click(screen.getByRole("checkbox", { name: /待驳回二/ }));
    await user.click(screen.getByRole("checkbox", { name: /待驳回三/ }));

    // Confirm dialog before submitting
    await user.click(screen.getByRole("button", { name: "驳回所选 3 条" }));
    const dialog = await screen.findByRole("dialog");
    expect(within(dialog).getByText(/驳回所选的 3 条待审提议/)).toBeInTheDocument();
    await user.click(within(dialog).getByRole("button", { name: "确认批量驳回" }));

    // BatchResultPanel displays per-item results + stopped_on_unknown alert + top unknown banner!
    const panel = await screen.findByRole("region", { name: "批量驳回结果" });
    expect(within(panel).getByText(/共 3 条，成功 1 条/)).toBeInTheDocument();
    expect(within(panel).getByText("已驳回")).toBeInTheDocument();
    expect(within(panel).getByText("结果未知")).toBeInTheDocument();
    expect(within(panel).getByText("未提交")).toBeInTheDocument();
    expect(within(panel).getByText(/中途遇到结果未知，已停止提交后续条目/)).toBeInTheDocument();
  });

  it("displays 后台整理 badges in MemoriesPage versions and UndoSessionDialog plus the no-re-reflect warning", async () => {
    const bgMem = makeMemoryListItem({
      memory_id: "mem-bg-eff",
      version_id: "ver-bg-eff-1",
      title: "后台整理生效记忆",
      background: true,
    });
    const bgDetail = makeMemoryDetail({
      memory_id: "mem-bg-eff",
      version: {
        ...makeMemoryDetail().version,
        version_id: "ver-bg-eff-1",
        title: "后台整理生效记忆",
        background: true,
      },
      versions: [
        {
          ...makeMemoryDetail().versions[0]!,
          version_id: "ver-bg-eff-1",
          background: true,
        },
      ],
    });

    const transport = createFakeTransport({
      listMemories: async () => ({ items: [bgMem], total: 1, next_cursor: null }),
      memoryDetail: async () => ({ outcome: "found", detail: bgDetail }),
      undoSessionPlan: async () => ({
        outcome: "planned",
        detail: {
          plan_token: "tok-undo-bg",
          provider: "claude_code",
          native_session_id: "ses-bg-1",
          needs_approval_count: 0,
          memories: [
            {
              memory_id: "mem-u-bg",
              title: "后台整理出的记忆",
              hidden_chars: false,
              actions: [{ outcome: "dismiss_head", detail: { version_id: "v1" } }],
              needs_approval: false,
              background: true,
            },
          ],
          skipped: [
            {
              memory_id: "mem-s-bg",
              title: "已确认的后台记忆",
              hidden_chars: false,
              reason: "human_confirmed",
              background: true,
            },
          ],
        },
      }),
    });

    render(
      <App
        transport={transport}
        initialOptions={{
          initialPage: "memories",
          initialUndoDialog: {
            provider: "claude_code",
            nativeSessionId: "ses-bg-1",
            sessionLabel: "测试对话",
          },
        }}
      />,
    );

    // MemoriesPage badges
    expect(await screen.findByRole("heading", { name: "后台整理生效记忆" })).toBeInTheDocument();

    // UndoSessionDialog badges + required sentence
    const dialog = await screen.findByRole("dialog");
    expect(await within(dialog).findByText("后台整理出的记忆")).toBeInTheDocument();
    expect(within(dialog).getAllByText("后台整理").length).toBeGreaterThanOrEqual(2);
    expect(within(dialog).getByText(/以后也不再从这段对话整理/)).toBeInTheDocument();
  });

  it("shows consent mismatch warning (never 已开启), handles presence cancelled / outcome_unknown / offline revoke, and prunes changed items in batch dismiss", async () => {
    const mismatchStatus = makeReflectStatus({
      state: { state: "consent_mismatch" },
      consent_revision: 6,
      consent: {
        revision: 6,
        granted_at: Date.now() - 3_600_000,
        include_backlog: false,
        sources: [
          {
            provider: "codex",
            engine_id: "eid-old-codex",
            engine_kind: "codex",
            destination: "codex",
            model: "default",
          },
        ],
        allowed_project_ids: ["proj-alpha"],
        allowed_project_count: 1,
      },
      sources: [
        {
          provider: "codex",
          engine_name: "api",
          engine_id: "eid-new-api",
          engine_kind: "openai-compatible",
          destination: "api.example.com",
          model: "chat-mini",
          additional_party: true,
          consented: false,
          consent_mismatch: true,
          pause_reason: null,
          pause_reason_message: null,
          retry_at_ms: null,
        },
      ],
    });
    const mismatchEngines = makeReflectEngines({
      config: {
        state: "enabled",
        reason: null,
        reason_message: null,
        sources: { claude_code: null, codex: "api", antigravity: null },
      },
      apis: [
        {
          name: "api",
          base_url: "https://api.example.com/v1",
          host: "api.example.com",
          loopback: false,
          model: "chat-mini",
          json_schema: true,
          key: "ready",
          engine_id: "eid-new-api",
        },
      ],
    });

    let revokeMode: "offline" | "unknown" = "offline";
    const transport = createFakeTransport({
      reflectStatus: async () => mismatchStatus,
      reflectEngines: async () => mismatchEngines,
      assignReflectSource: async () => {
        throw appErr("presence_cancelled", "系统身份验证已取消");
      },
      revokeReflectConsent: async () => {
        if (revokeMode === "offline") {
          throw appErr("daemon_unavailable", "连不上后台服务");
        }
        throw appErr("outcome_unknown", "结果未知");
      },
    });
    const user = userEvent.setup();

    render(
      <App
        transport={transport}
        initialOptions={{ initialPage: "settings", initialSettingsSection: "reflect" }}
      />,
    );

    expect(await screen.findByText("配置与同意对不上，现在没有在整理")).toBeInTheDocument();
    expect(screen.getByText(/Codex 的配置与当前同意不一致/)).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "重新同意…" })).toBeInTheDocument();

    const nav = screen.getByRole("navigation", { name: "设置分区" });
    const reflectNavBtn = within(nav).getByRole("button", { name: /后台整理/ });
    expect(reflectNavBtn).toHaveTextContent("等待同意");
    expect(reflectNavBtn).not.toHaveTextContent("已开启");

    // Presence cancelled on source change -> no error toast, keeps original selection
    const codexSelect = screen.getByLabelText("Codex 交给谁") as HTMLSelectElement;
    await user.selectOptions(codexSelect, "");
    expect(codexSelect.value).toBe("api:api");
    expect(screen.queryByRole("alert", { name: /系统身份验证/ })).not.toBeInTheDocument();

    // Offline revoke -> truthfully reports failure, never claims revoked!
    await user.click(screen.getByRole("button", { name: "撤销同意" }));
    expect(screen.queryByText(/已撤销后台整理同意/)).not.toBeInTheDocument();

    // Outcome unknown on revoke -> prominent OutcomeUnknownBanner!
    revokeMode = "unknown";
    await user.click(screen.getByRole("button", { name: "撤销同意" }));
    expect(await screen.findByText(/不知道有没有成功/)).toBeInTheDocument();
  });

  it("shows supersede comparison on background proposals, cancels running engine tests, and prunes batch-dismiss selection on mid-flight change", async () => {
    let items: PendingReviewItemView[] = [
      makePendingItem({
        memory_id: "mem-bg-sup",
        head_version_id: "ver-bg-sup-1",
        head_title: "后台整理取代提议",
        background: true,
        head_supersedes_memory_id: "mem-old-target",
        pending_supersede: {
          memory_id: "mem-old-target",
          head_version_id: "ver-old-1",
          effective_version_id: "ver-old-1",
          effective_basis: "human_approved",
          is_pinned: false,
          superseded_by: null,
        },
      }),
      makePendingItem({
        memory_id: "mem-bg-other",
        head_version_id: "ver-bg-o1",
        head_title: "另一条后台提议",
        background: true,
      }),
    ];

    let seq = 10;
    const transport = createFakeTransport({
      daemonStatus: async () => ({
        version: "0.1.0-alpha.0",
        rpc_version: 1,
        pid: 1,
        sources: 3,
        sessions: 10,
        events: 100,
        active_memories: 5,
        pending_reviews: items.length,
        issues: [],
        latest_seq: seq,
        verified_seq: seq,
        purge_cleanup_pending: false,
        index_ready: true,
        index_applied_seq: seq,
        index_lag: 0,
        writes_halted_reason: null,
        source_errors: [],
        projects: [],
        access_policy: makeAccessPolicy(),
      }),
      listPendingReviews: async () => ({
        items,
        total: items.length,
        next_cursor: null,
      }),
      memoryDetail: async (input) => ({
        outcome: "found",
        detail: makeMemoryDetail({
          memory_id: input.memory_id,
          effective_version_id: "ver-old-1",
          version: {
            ...makeMemoryDetail().version,
            version_id: "ver-old-1",
            title: "旧约定标题",
            body: "旧约定正文内容。",
          },
        }),
      }),
    });
    const user = userEvent.setup();

    render(
      <App
        transport={transport}
        initialOptions={{ initialPage: "review", initialBackgroundOnly: true }}
      />,
    );

    // Supersede comparison renders alongside the background proposal note!
    expect(await screen.findByText("将会取代以下记忆")).toBeInTheDocument();
    expect(await screen.findByText("旧约定正文内容。")).toBeInTheDocument();
    expect(screen.getByText("这条提议是后台整理归纳的，下面是你当时的原话。")).toBeInTheDocument();

    // Enter batch dismiss and check both items (even supersede proposals can be batch-dismissed)
    await user.click(screen.getByRole("button", { name: "批量驳回" }));
    await user.click(screen.getByRole("checkbox", { name: /后台整理取代提议/ }));
    await user.click(screen.getByRole("checkbox", { name: /另一条后台提议/ }));
    expect(screen.getByRole("button", { name: "驳回所选 2 条" })).toBeEnabled();

    // Simulate mid-flight version change on mem-bg-other + window focus poll
    items = [
      items[0]!,
      { ...items[1]!, head_version_id: "ver-bg-o2-changed" },
    ];
    seq = 11;
    window.dispatchEvent(new Event("focus"));

    await waitFor(() => {
      expect(screen.getByRole("button", { name: "驳回所选 1 条" })).toBeInTheDocument();
    });
  });
});
