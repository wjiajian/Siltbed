import { render, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { describe, expect, it } from "vitest";
import { App } from "../App";
import { formatReflectDaemonReloadNotice, withOldKeyRetainedNote } from "../utils/reflectFormat";
import type {
  AppError,
  ReflectEnginesView,
  ReflectStatusView,
} from "../bindings";
import {
  createFakeTransport,
  makeEmbeddingProjects,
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

describe("R2 UI fix1: per-source status & daemon-authoritative overall state", () => {
  const one = {
    provider: "claude_code" as const,
    engine_kind: "claude-code" as const,
    engine_id: "a",
    destination: "claude",
    model: "default",
  };
  const two = {
    provider: "codex" as const,
    engine_kind: "codex" as const,
    engine_id: "b",
    destination: "codex",
    model: "default",
  };
  const baseFlags = {
    additional_party: false,
    consented: true,
    consent_mismatch: false,
    pause_reason: null,
    pause_reason_message: null,
    retry_at_ms: null,
  };
  const consent = {
    revision: 1,
    granted_at: Date.now() - 3_600_000,
    allowed_project_ids: ["proj-alpha"],
    allowed_project_count: 1,
    include_backlog: false,
    sources: [one, two],
  };
  const mixedEngines = makeReflectEngines({
    config: {
      state: "enabled",
      reason: null,
      reason_message: null,
      sources: { claude_code: "claude-code", codex: "codex", antigravity: null },
    },
    agents: [
      {
        kind: "claude-code",
        detected: "/usr/bin/claude",
        configured: {
          name: "claude-code",
          program: "/usr/bin/claude",
          engine_id: "a",
          executable: true,
          model: null,
        },
      },
      {
        kind: "codex",
        detected: "/usr/bin/codex",
        configured: {
          name: "codex",
          program: "/usr/bin/codex",
          engine_id: "new",
          executable: true,
          model: "other",
        },
      },
    ],
  });

  function openReflect(status: ReflectStatusView, catalog: ReflectEnginesView) {
    const transport = createFakeTransport({
      reflectStatus: async () => status,
      reflectEngines: async () => catalog,
    });
    render(
      <App
        transport={transport}
        initialOptions={{ initialPage: "settings", initialSettingsSection: "reflect" }}
      />,
    );
    return transport;
  }

  it("1a-2: a paused consented source is listed as paused, not as still running", async () => {
    const three = { ...one, provider: "antigravity" as const, engine_id: "a" };
    openReflect(
      makeReflectStatus({
        state: { state: "idle" },
        consent: { ...consent, sources: [one, two, three] },
        consent_revision: 1,
        sources: [
          { ...one, ...baseFlags, engine_name: "claude-code" },
          {
            ...two,
            ...baseFlags,
            engine_name: "codex",
            engine_id: "new",
            consented: false,
            consent_mismatch: true,
          },
          {
            ...three,
            ...baseFlags,
            engine_name: "claude-code",
            pause_reason: "timeout",
            pause_reason_message: "超时",
          },
        ],
      }),
      {
        ...mixedEngines,
        config: {
          ...mixedEngines.config,
          sources: { claude_code: "claude-code", codex: "codex", antigravity: "claude-code" },
        },
      },
    );
    expect(
      await screen.findByText(
        "还在整理：Claude Code。已同意但暂停中：Antigravity。已停下，要重新同意：Codex。",
      ),
    ).toBeInTheDocument();
  });

  it("1a: partial consent mismatch while running shows per-source active vs re-consent, never says 现在没有在整理", async () => {
    openReflect(
      makeReflectStatus({
        state: { state: "running" },
        consent,
        consent_revision: 1,
        reflected_today: 4,
        sources: [
          { ...one, ...baseFlags, engine_name: "claude-code" },
          {
            ...two,
            ...baseFlags,
            engine_name: "codex",
            engine_id: "new",
            model: "other",
            consented: false,
            consent_mismatch: true,
          },
        ],
      }),
      mixedEngines,
    );

    await screen.findByText("交给谁");
    expect(screen.queryByText(/现在没有在整理/)).not.toBeInTheDocument();
    expect(screen.getByText(/部分来源要重新同意/)).toBeInTheDocument();
    expect(screen.getAllByText(/Claude Code.*在整理|在整理.*Claude Code/).length).toBeGreaterThan(
      0,
    );
    expect(
      screen.getAllByText(/Codex.*要重新同意|要重新同意.*Codex/).length,
    ).toBeGreaterThan(0);

    // Overall left-nav state follows daemon's reported state ("整理中")
    const nav = screen.getByRole("navigation", { name: "设置分区" });
    expect(within(nav).getByRole("button", { name: /后台整理/ })).toHaveTextContent("整理中");
    expect(screen.getAllByRole("button", { name: "撤销同意" })[0]).toBeEnabled();
  });

  it("1b: daemon state off with old consent says 未开启 + 以前的同意还留着, never 已开启后台整理, and allows revoke", async () => {
    const transport = openReflect(
      makeReflectStatus({
        state: { state: "off" },
        consent,
        consent_revision: 1,
        sources: [],
      }),
      makeReflectEngines({ agents: mixedEngines.agents }),
    );
    const user = userEvent.setup();

    await screen.findByText("交给谁");
    expect(screen.queryByText("已开启后台整理")).not.toBeInTheDocument();
    expect(screen.getByText(/以前的同意还留着/)).toBeInTheDocument();

    const nav = screen.getByRole("navigation", { name: "设置分区" });
    expect(within(nav).getByRole("button", { name: /后台整理/ })).toHaveTextContent("未开启");

    await user.click(screen.getByRole("button", { name: "撤销同意" }));
    expect(transport.revokeReflectConsent).toHaveBeenCalledTimes(1);
  });

  it("1c: non-running daemon states (human_only, awaiting_consent, paused, config_invalid) with non-null consent never say 已开启 and keep 撤销同意 clickable", async () => {
    const nonActiveStates: Array<{
      state: ReflectStatusView["state"];
      expectedNav: string;
    }> = [
      { state: { state: "human_only" }, expectedNav: "已暂停（仅人类可见）" },
      { state: { state: "awaiting_consent" }, expectedNav: "等待同意" },
      {
        state: {
          state: "paused",
          reason: "rate_limited",
          reason_message: "限流",
          retry_at_ms: null,
        },
        expectedNav: "已暂停（额度受限）",
      },
      {
        state: {
          state: "config_invalid",
          reason: "invalid_toml",
          reason_message: "格式错",
        },
        expectedNav: "配置有问题",
      },
    ];

    for (const tc of nonActiveStates) {
      const { unmount } = render(
        <App
          transport={createFakeTransport({
            reflectStatus: async () =>
              makeReflectStatus({
                state: tc.state,
                consent,
                consent_revision: 1,
                sources: [{ ...one, ...baseFlags, engine_name: "claude-code" }],
              }),
            reflectEngines: async () =>
              makeReflectEngines({
                config: {
                  state: tc.state.state === "config_invalid" ? "invalid" : "enabled",
                  reason: tc.state.state === "config_invalid" ? "invalid_toml" : null,
                  reason_message: null,
                  sources: { claude_code: "claude-code", codex: null, antigravity: null },
                },
                agents: mixedEngines.agents,
              }),
          })}
          initialOptions={{ initialPage: "settings", initialSettingsSection: "reflect" }}
        />,
      );

      await screen.findByText("交给谁");
      expect(screen.queryByText(/已开启后台整理/)).not.toBeInTheDocument();
      const nav = screen.getByRole("navigation", { name: "设置分区" });
      const navBtn = within(nav).getByRole("button", { name: /后台整理/ });
      expect(navBtn).toHaveTextContent(tc.expectedNav);
      expect(navBtn).not.toHaveTextContent("已开启");
      expect(screen.getAllByRole("button", { name: "撤销同意" })[0]).toBeEnabled();
      unmount();
    }
  });

  it("1d: local config just changed while daemon status has not caught up says 刚改过，后台可能还在按原来的整理 (never asserts stopped or enabled)", async () => {
    // Local config already switched Claude Code to model "opus" (engine_id "eid-new"),
    // while daemon status STILL reports idle with old engine_id "a"!
    const aheadEngines = makeReflectEngines({
      config: {
        state: "enabled",
        reason: null,
        reason_message: null,
        sources: { claude_code: "claude-code", codex: null, antigravity: null },
      },
      agents: [
        {
          kind: "claude-code",
          detected: "/usr/bin/claude",
          configured: {
            name: "claude-code",
            program: "/usr/bin/claude",
            engine_id: "eid-new",
            executable: true,
            model: "opus",
          },
        },
        { kind: "codex", detected: null, configured: null },
      ],
    });
    const laggingDaemonStatus = makeReflectStatus({
      state: { state: "idle" },
      consent: {
        ...consent,
        sources: [one],
      },
      consent_revision: 1,
      reflected_today: 3,
      sources: [{ ...one, ...baseFlags, engine_name: "claude-code" }],
    });

    openReflect(laggingDaemonStatus, aheadEngines);

    await screen.findByText("交给谁");
    expect(screen.getByText(/刚改过，后台可能还在按原来的整理/)).toBeInTheDocument();
    expect(screen.queryByText(/现在没有在整理/)).not.toBeInTheDocument();
    expect(screen.queryByText("已开启后台整理")).not.toBeInTheDocument();

    const nav = screen.getByRole("navigation", { name: "设置分区" });
    const navBtn = within(nav).getByRole("button", { name: /后台整理/ });
    expect(navBtn).not.toHaveTextContent("已开启");
    expect(screen.getAllByRole("button", { name: "撤销同意" })[0]).toBeEnabled();
  });

  it("1e: all sources mismatching consent says 配置与同意对不上，现在没有在整理", async () => {
    openReflect(
      makeReflectStatus({
        state: { state: "consent_mismatch" },
        consent,
        consent_revision: 1,
        sources: [
          {
            ...one,
            ...baseFlags,
            engine_name: "claude-code",
            engine_id: "new-a",
            consented: false,
            consent_mismatch: true,
          },
          {
            ...two,
            ...baseFlags,
            engine_name: "codex",
            engine_id: "new-b",
            consented: false,
            consent_mismatch: true,
          },
        ],
      }),
      makeReflectEngines({
        config: {
          state: "enabled",
          reason: null,
          reason_message: null,
          sources: { claude_code: "claude-code", codex: "codex", antigravity: null },
        },
        agents: [
          {
            kind: "claude-code",
            detected: "/usr/bin/claude",
            configured: {
              name: "claude-code",
              program: "/usr/bin/claude",
              engine_id: "new-a",
              executable: true,
              model: null,
            },
          },
          {
            kind: "codex",
            detected: "/usr/bin/codex",
            configured: {
              name: "codex",
              program: "/usr/bin/codex",
              engine_id: "new-b",
              executable: true,
              model: null,
            },
          },
        ],
      }),
    );

    await screen.findByText("交给谁");
    expect(screen.getByText("配置与同意对不上，现在没有在整理")).toBeInTheDocument();
    expect(screen.queryByText("已开启后台整理")).not.toBeInTheDocument();
    expect(screen.getByRole("button", { name: "重新同意…" })).toBeEnabled();
    expect(screen.getByRole("button", { name: "撤销同意" })).toBeEnabled();
    const nav = screen.getByRole("navigation", { name: "设置分区" });
    expect(within(nav).getByRole("button", { name: /后台整理/ })).toHaveTextContent("等待同意");
  });
});

describe("R2 UI fix1: non-preemptive toast, stale test invalidation, and preflight cancel", () => {
  it("2: grantConsent toast only says 同意已保存。 and lets re-read daemon status (e.g. human_only) decide the page state", async () => {
    let consented = false;
    const engines = makeReflectEngines({
      config: {
        state: "enabled",
        reason: null,
        reason_message: null,
        sources: { claude_code: "claude-code", codex: null, antigravity: null },
      },
      agents: [
        {
          kind: "claude-code",
          detected: "/usr/bin/claude",
          configured: {
            name: "claude-code",
            program: "/usr/bin/claude",
            engine_id: "eid-c",
            executable: true,
            model: "sonnet",
          },
        },
        { kind: "codex", detected: null, configured: null },
      ],
    });
    const transport = createFakeTransport({
      reflectStatus: async () =>
        consented
          ? makeReflectStatus({
              state: { state: "human_only" },
              consent_revision: 2,
              consent: {
                revision: 2,
                granted_at: Date.now(),
                include_backlog: false,
                sources: [
                  {
                    provider: "claude_code",
                    engine_id: "eid-c",
                    engine_kind: "claude-code",
                    destination: "claude",
                    model: "sonnet",
                  },
                ],
                allowed_project_ids: ["proj-alpha"],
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
                  pause_reason: null,
                  pause_reason_message: null,
                  retry_at_ms: null,
                },
              ],
            })
          : makeReflectStatus({ state: { state: "awaiting_consent" }, consent_revision: 1 }),
      reflectEngines: async () => engines,
      embeddingProjects: async () => makeEmbeddingProjects(),
      reflectConsentPreview: async () =>
        makeReflectConsentPreview({
          sources: [
            {
              provider: "claude_code",
              engine_id: "eid-c",
              engine_kind: "claude-code",
              destination: "claude",
              model: "sonnet",
            },
          ],
          consent_revision: 1,
        }),
      grantReflectConsent: async (input) => {
        consented = true;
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
    await user.click(await screen.findByLabelText(/示例项目甲/));
    await user.click(screen.getByRole("button", { name: "下一步" }));
    await user.click(await screen.findByLabelText("我知道这些对话会发出去"));
    await user.click(screen.getByRole("button", { name: "同意并开始" }));

    expect(await screen.findByText("同意已保存。")).toBeInTheDocument();
    expect(screen.queryByText(/已同意并开启/)).not.toBeInTheDocument();
    // Re-read daemon state is human_only -> never claims 已开启!
    expect(await screen.findByText("已暂停：当前处于「仅人类可见」")).toBeInTheDocument();
    expect(screen.queryByText("已开启后台整理")).not.toBeInTheDocument();
  });

  it("3a: discards late test result and shows 配置改过了，请重新测试 when json_schema changes mid-test (same engine_id)", async () => {
    let api = {
      name: "api",
      base_url: "https://example.org/v1",
      host: "example.org",
      model: "m",
      key: "none" as const,
      json_schema: false,
      loopback: false,
      engine_id: "same-id",
    };
    const pending = deferred<{
      engine_name: string;
      engine_id: string;
      elapsed_ms: number;
      proposals: number;
      dropped: number;
    }>();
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
          apis: [api],
        }),
      testReflectEngine: async () => pending.promise,
      saveReflectApi: async (input) => {
        api = { ...api, json_schema: input.json_schema };
        return { api, daemon: "reloaded" };
      },
    });
    const user = userEvent.setup();

    render(
      <App
        transport={transport}
        initialOptions={{ initialPage: "settings", initialSettingsSection: "reflect" }}
      />,
    );

    await user.click(await screen.findByRole("button", { name: "测试" }));
    await screen.findByText("正在测试…");

    await user.click(screen.getByRole("button", { name: "编辑" }));
    await user.click(screen.getByRole("checkbox", { name: /支持限定返回格式/ }));
    await user.click(screen.getByRole("button", { name: "保存" }));

    await screen.findByText("正在测试…");
    expect(api.json_schema).toBe(true);

    pending.resolve({
      engine_name: "api",
      engine_id: "same-id",
      elapsed_ms: 1234,
      proposals: 1,
      dropped: 0,
    });

    await screen.findByRole("button", { name: "测试" });
    expect(screen.queryByText(/测试成功/)).not.toBeInTheDocument();
    expect(screen.getByText(/配置改过了，请重新测试/)).toBeInTheDocument();
  });

  it("3b: clears displayed result on key rotation even when save fails, and invalidates in-flight test on outcome_unknown save", async () => {
    const api = {
      name: "api",
      base_url: "https://example.org/v1",
      host: "example.org",
      model: "m",
      key: "ready" as const,
      json_schema: false,
      loopback: false,
      engine_id: "same-id",
    };
    let testCall = 0;
    const secondTest = deferred<{
      engine_name: string;
      engine_id: string;
      elapsed_ms: number;
      proposals: number;
      dropped: number;
    }>();
    let saveMode: "fail" | "unknown" = "fail";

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
          apis: [api],
        }),
      testReflectEngine: async () => {
        testCall += 1;
        if (testCall === 1) {
          return {
            engine_name: "api",
            engine_id: "same-id",
            elapsed_ms: 400,
            proposals: 1,
            dropped: 0,
          };
        }
        return secondTest.promise;
      },
      saveReflectApi: async () => {
        if (saveMode === "fail") {
          throw appErr("daemon_error", "写密钥失败", "secret_io_error");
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

    // 1. Run test -> succeeds and displays result
    await user.click(await screen.findByRole("button", { name: "测试" }));
    expect(await screen.findByText(/测试成功/)).toBeInTheDocument();

    // 2. Rotate key only -> save FAILS -> go back -> previous displayed result MUST be cleared!
    await user.click(screen.getByRole("button", { name: "编辑" }));
    await user.type(screen.getByLabelText(/密钥/), "sk-new-key-only");
    await user.click(screen.getByRole("button", { name: "保存" }));
    expect((await screen.findAllByText(/读写密钥文件失败/)).length).toBeGreaterThan(0);
    await user.click(screen.getByRole("button", { name: "后台整理" }));
    expect(screen.queryByText(/测试成功/)).not.toBeInTheDocument();

    // 3. Start second test -> edit & save hits outcome_unknown -> late result MUST be invalidated!
    saveMode = "unknown";
    await user.click(screen.getByRole("button", { name: "测试" }));
    await screen.findByText("正在测试…");
    await user.click(screen.getByRole("button", { name: "编辑" }));
    await user.click(screen.getByRole("checkbox", { name: /支持限定返回格式/ }));
    await user.click(screen.getByRole("button", { name: "保存" }));
    await user.click(screen.getByRole("button", { name: "后台整理" }));

    secondTest.resolve({
      engine_name: "api",
      engine_id: "same-id",
      elapsed_ms: 900,
      proposals: 2,
      dropped: 0,
    });
    await screen.findByRole("button", { name: "测试" });
    expect(screen.queryByText(/测试成功/)).not.toBeInTheDocument();
    expect(screen.getByText(/配置改过了，请重新测试/)).toBeInTheDocument();
  });

  it("3c: editing local agent model (even if save fails) clears displayed result and invalidates in-flight test", async () => {
    let call = 0;
    const inflight = deferred<{
      engine_name: string;
      engine_id: string;
      elapsed_ms: number;
      proposals: number;
      dropped: number;
    }>();
    const transport = createFakeTransport({
      reflectStatus: async () => makeReflectStatus({ state: { state: "awaiting_consent" } }),
      reflectEngines: async () =>
        makeReflectEngines({
          config: {
            state: "enabled",
            reason: null,
            reason_message: null,
            sources: { claude_code: "claude-code", codex: null, antigravity: null },
          },
          agents: [
            {
              kind: "claude-code",
              detected: "/usr/bin/claude",
              configured: {
                name: "claude-code",
                program: "/usr/bin/claude",
                engine_id: "eid-c",
                executable: true,
                model: null,
              },
            },
            { kind: "codex", detected: null, configured: null },
          ],
        }),
      testReflectEngine: async () => {
        call += 1;
        if (call === 1) {
          return {
            engine_name: "claude-code",
            engine_id: "eid-c",
            elapsed_ms: 350,
            proposals: 1,
            dropped: 0,
          };
        }
        return inflight.promise;
      },
      setReflectAgent: async () => {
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

    // 1. Run test -> succeeds
    await user.click(await screen.findByRole("button", { name: "测试" }));
    expect(await screen.findByText(/测试成功/)).toBeInTheDocument();

    // 2. Edit local agent model -> fails with outcome_unknown -> prior displayed result cleared
    const modelInput = screen.getByLabelText("本机 Claude Code 模型");
    await user.type(modelInput, "claude-opus-4-6");
    await user.click(screen.getByRole("button", { name: "保存模型" }));
    await waitFor(() => {
      expect(screen.queryByText(/测试成功/)).not.toBeInTheDocument();
    });

    // 3. Start second test -> save model again -> late test result MUST become stale notice
    await user.click(screen.getByRole("button", { name: "测试" }));
    await screen.findByText("正在测试…");
    await user.clear(modelInput);
    await user.type(modelInput, "claude-sonnet-4-6");
    await user.click(screen.getByRole("button", { name: "保存模型" }));

    inflight.resolve({
      engine_name: "claude-code",
      engine_id: "eid-c",
      elapsed_ms: 800,
      proposals: 1,
      dropped: 0,
    });
    await screen.findByRole("button", { name: "测试" });
    expect(screen.queryByText(/测试成功/)).not.toBeInTheDocument();
    expect(screen.getByText(/配置改过了，请重新测试/)).toBeInTheDocument();
  });

  it("4: cancelling a test during preflight/presence immediately exits testing state and discards late result", async () => {
    const preflightTest = deferred<{
      engine_name: string;
      engine_id: string;
      elapsed_ms: number;
      proposals: number;
      dropped: number;
    }>();
    const transport = createFakeTransport({
      reflectStatus: async () => makeReflectStatus({ state: { state: "awaiting_consent" } }),
      reflectEngines: async () =>
        makeReflectEngines({
          config: {
            state: "enabled",
            reason: null,
            reason_message: null,
            sources: { claude_code: "claude-code", codex: null, antigravity: null },
          },
          agents: [
            {
              kind: "claude-code",
              detected: "/usr/bin/claude",
              configured: {
                name: "claude-code",
                program: "/usr/bin/claude",
                engine_id: "eid-c",
                executable: true,
                model: null,
              },
            },
            { kind: "codex", detected: null, configured: null },
          ],
        }),
      testReflectEngine: async () => preflightTest.promise,
      cancelReflectTest: async () => ({ state: "idle" }),
    });
    const user = userEvent.setup();

    render(
      <App
        transport={transport}
        initialOptions={{ initialPage: "settings", initialSettingsSection: "reflect" }}
      />,
    );

    await user.click(await screen.findByRole("button", { name: "测试" }));
    expect(await screen.findByText("正在测试…")).toBeInTheDocument();

    // Cancel while testReflectEngine is still pending (reading config / waiting presence)
    await user.click(screen.getByRole("button", { name: "取消测试" }));

    // Immediately exits testing state without waiting for preflightTest to settle!
    await waitFor(() => {
      expect(screen.queryByText("正在测试…")).not.toBeInTheDocument();
      expect(screen.getByRole("button", { name: "测试" })).toBeEnabled();
    });

    // Late response from cancelled test MUST be completely discarded!
    preflightTest.resolve({
      engine_name: "claude-code",
      engine_id: "eid-c",
      elapsed_ms: 500,
      proposals: 1,
      dropped: 0,
    });
    await new Promise((r) => setTimeout(r, 30));
    expect(screen.queryByText(/测试成功/)).not.toBeInTheDocument();

    // Also verify late rejection after cancel does not surface an error result.
    const secondTest = deferred<{
      engine_name: string;
      engine_id: string;
      elapsed_ms: number;
      proposals: number;
      dropped: number;
    }>();
    transport.testReflectEngine.mockImplementationOnce(async () => secondTest.promise);
    await user.click(screen.getByRole("button", { name: "测试" }));
    await screen.findByText("正在测试…");
    await user.click(screen.getByRole("button", { name: "取消测试" }));
    await waitFor(() => {
      expect(screen.queryByText("正在测试…")).not.toBeInTheDocument();
    });
    secondTest.reject(appErr("daemon_error", "timeout", "timeout"));
    await new Promise((r) => setTimeout(r, 30));
    expect(screen.queryByText(/测试失败/)).not.toBeInTheDocument();
  });
});

describe("old key file retained note (§11.2)", () => {
  it("only warns when the backend kept the previous key file", () => {
    const base = formatReflectDaemonReloadNotice("自定义接口 b.example 已保存", "failed");
    expect(withOldKeyRetainedNote(base, undefined)).toEqual(base);
    expect(withOldKeyRetainedNote(base, false)).toEqual(base);
    const kept = withOldKeyRetainedNote({ message: "配置已保存。", severity: "success" }, true);
    expect(kept.severity).toBe("warning");
    expect(kept.message).toContain("原来的密钥文件先留着");
  });
});
