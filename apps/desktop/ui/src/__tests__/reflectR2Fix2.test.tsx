import { act, render, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { describe, expect, it } from "vitest";
import { App } from "../App";
import type { AppError, ReflectApiEngineView, ReflectEnginesView } from "../bindings";
import {
  shouldApplyReflectTestCancel,
  translateReflectErrorCode,
} from "../utils/reflectFormat";
import {
  createFakeTransport,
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

const reflectOptions = {
  initialPage: "settings" as const,
  initialSettingsSection: "reflect" as const,
};

const baseApi: ReflectApiEngineView = {
  name: "api",
  base_url: "https://example.org/v1",
  host: "example.org",
  model: "m",
  key: "none",
  json_schema: false,
  loopback: false,
  engine_id: "same-id",
};

function makeApiCatalog(overrides: Partial<ReflectApiEngineView> = {}): ReflectEnginesView {
  return makeReflectEngines({
    config: {
      state: "enabled",
      reason: null,
      reason_message: null,
      sources: { claude_code: "api", codex: null, antigravity: null },
    },
    apis: [{ ...baseApi, ...overrides }],
  });
}

const okTestResult = {
  engine_name: "api",
  engine_id: "same-id",
  elapsed_ms: 1000,
  proposals: 1,
  dropped: 0,
};

describe("R2 UI fix2: broken local config vs daemon state", () => {
  const source = {
    provider: "claude_code" as const,
    engine_kind: "openai-compatible" as const,
    engine_id: "same-id",
    destination: "example.org",
    model: "m",
  };
  const runningStatus = makeReflectStatus({
    state: { state: "running" },
    consent_revision: 1,
    reflected_today: 2,
    consent: {
      revision: 1,
      granted_at: Date.now() - 3_600_000,
      allowed_project_ids: ["proj-alpha"],
      allowed_project_count: 1,
      include_backlog: false,
      sources: [source],
    },
    sources: [
      {
        ...source,
        engine_name: "api",
        additional_party: true,
        consented: true,
        consent_mismatch: false,
        pause_reason: null,
        pause_reason_message: null,
        retry_at_ms: null,
      },
    ],
  });

  it("1a: local config invalid or unreadable while daemon is running shows 后台可能还在按原来的整理, keeps runtime & per-source status & 撤销同意, never says 现在没有在整理", async () => {
    for (const localState of ["invalid", "unreadable"] as const) {
      const transport = createFakeTransport({
        reflectStatus: async () => runningStatus,
        reflectEngines: async () =>
          makeReflectEngines({
            config: {
              state: localState,
              reason: localState === "invalid" ? "invalid_toml" : "config_unreadable",
              reason_message: "本地配置损坏",
              sources: { claude_code: null, codex: null, antigravity: null },
            },
          }),
      });

      const { unmount } = render(
        <App transport={transport} initialOptions={reflectOptions} />,
      );

      await screen.findByText("交给谁");
      expect(screen.getByText("配置有问题，后台可能还在按原来的整理")).toBeInTheDocument();
      expect(screen.queryByText(/现在没有在整理/)).not.toBeInTheDocument();

      // Runtime card & per-source status still shown from daemon state
      expect(screen.getByText("运行情况")).toBeInTheDocument();
      expect(screen.getByText("正在整理中")).toBeInTheDocument();
      expect(screen.getByText("Claude Code：在整理")).toBeInTheDocument();

      // Unique enabled "撤销同意" button
      expect(screen.getByRole("button", { name: "撤销同意" })).toBeEnabled();

      // Left nav shows 配置有问题
      const nav = screen.getByRole("navigation", { name: "设置分区" });
      expect(within(nav).getByRole("button", { name: /后台整理/ })).toHaveTextContent("配置有问题");
      unmount();
    }
  });

  it("1b: daemon config_invalid itself says 配置有问题，现在没有在整理 and hides runtime card", async () => {
    const transport = createFakeTransport({
      reflectStatus: async () =>
        makeReflectStatus({
          state: {
            state: "config_invalid",
            reason: "invalid_toml",
            reason_message: "格式错",
          },
          consent_revision: 1,
          consent: runningStatus.consent,
          sources: [],
        }),
      reflectEngines: async () =>
        makeReflectEngines({
          config: {
            state: "invalid",
            reason: "invalid_toml",
            reason_message: "格式错",
            sources: { claude_code: null, codex: null, antigravity: null },
          },
        }),
    });

    render(<App transport={transport} initialOptions={reflectOptions} />);

    await screen.findByText("交给谁");
    expect(screen.getByText("配置有问题，现在没有在整理")).toBeInTheDocument();
    expect(screen.queryByText("运行情况")).not.toBeInTheDocument();
    expect(screen.getByRole("button", { name: "撤销同意" })).toBeEnabled();

    const nav = screen.getByRole("navigation", { name: "设置分区" });
    expect(within(nav).getByRole("button", { name: /后台整理/ })).toHaveTextContent("配置有问题");
  });

  it("1b-2: broken local config while the daemon reports off does not suggest it may still run", async () => {
    const transport = createFakeTransport({
      reflectStatus: async () =>
        makeReflectStatus({
          state: { state: "off" },
          consent: null,
          consent_revision: 0,
          sources: [],
        }),
      reflectEngines: async () =>
        makeReflectEngines({
          config: {
            state: "invalid",
            reason: "invalid_toml",
            reason_message: "格式错",
            sources: { claude_code: null, codex: null, antigravity: null },
          },
        }),
    });
    render(<App transport={transport} initialOptions={reflectOptions} />);
    expect(await screen.findByText("本地配置有问题")).toBeInTheDocument();
    expect(screen.queryByText(/可能还在按原来的整理/)).not.toBeInTheDocument();
  });

  it("1c: local config invalid when daemon status failed to load does not claim running or stopped", async () => {
    const transport = createFakeTransport({
      reflectStatus: async () => {
        throw appErr("daemon_error", "读取状态失败");
      },
      reflectEngines: async () =>
        makeReflectEngines({
          config: {
            state: "invalid",
            reason: "invalid_toml",
            reason_message: "格式错",
            sources: { claude_code: null, codex: null, antigravity: null },
          },
        }),
    });

    render(<App transport={transport} initialOptions={reflectOptions} />);

    await screen.findByText("交给谁");
    expect(screen.getByText("没有读到后台整理状态")).toBeInTheDocument();
    expect(screen.getByText("本地配置有问题")).toBeInTheDocument();
    expect(screen.queryByText(/现在没有在整理/)).not.toBeInTheDocument();
    expect(screen.queryByText(/后台可能还在按原来的整理/)).not.toBeInTheDocument();
    expect(screen.getByRole("button", { name: "撤销同意" })).toBeEnabled();

    const nav = screen.getByRole("navigation", { name: "设置分区" });
    expect(within(nav).getByRole("button", { name: /后台整理/ })).toHaveTextContent("没有读到");
  });
});

describe("R2 UI fix2: external config change invalidates test results", () => {
  it("2a: keeps test result on unchanged reload, clears it when json_schema / model / base_url / program changes externally", async () => {
    let currentApi: ReflectApiEngineView = { ...baseApi };
    let engineLoads = 0;
    const transport = createFakeTransport({
      reflectStatus: async () => makeReflectStatus({ state: { state: "awaiting_consent" } }),
      reflectEngines: async () => {
        engineLoads += 1;
        return makeApiCatalog(currentApi);
      },
      testReflectEngine: async () => okTestResult,
    });
    const user = userEvent.setup();

    render(<App transport={transport} initialOptions={reflectOptions} />);

    await user.click(await screen.findByRole("button", { name: "测试" }));
    expect(await screen.findByText(/测试成功/)).toBeInTheDocument();

    // Unchanged focus reload MUST NOT clear the valid test result!
    const loadsBeforeSame = engineLoads;
    act(() => {
      window.dispatchEvent(new Event("focus"));
    });
    await waitFor(() => expect(engineLoads).toBeGreaterThan(loadsBeforeSame));
    expect(screen.getByText(/测试成功/)).toBeInTheDocument();

    // External json_schema change (same engine_id!) MUST clear the old result!
    currentApi = { ...currentApi, json_schema: true };
    const loadsBeforeSchema = engineLoads;
    act(() => {
      window.dispatchEvent(new Event("focus"));
    });
    await waitFor(() => expect(engineLoads).toBeGreaterThan(loadsBeforeSchema));

    await user.click(screen.getByRole("button", { name: "编辑" }));
    expect(screen.getByRole("checkbox", { name: /支持限定返回格式/ })).toBeChecked();
    await user.click(screen.getByRole("button", { name: "取消" }));
    await screen.findByText("交给谁");
    expect(screen.queryByText(/测试成功/)).not.toBeInTheDocument();

    // Re-test under new config -> succeeds -> external model change (even with same engine_id) clears it!
    await user.click(screen.getByRole("button", { name: "测试" }));
    expect(await screen.findByText(/测试成功/)).toBeInTheDocument();

    currentApi = { ...currentApi, model: "m-v2" };
    const loadsBeforeModel = engineLoads;
    act(() => {
      window.dispatchEvent(new Event("focus"));
    });
    await waitFor(() => expect(engineLoads).toBeGreaterThan(loadsBeforeModel));
    await waitFor(() => {
      expect(screen.queryByText(/测试成功/)).not.toBeInTheDocument();
    });
  });

  it("2b: external config change while test is in-flight marks late result as 配置改过了，请重新测试", async () => {
    let schema = false;
    let engineLoads = 0;
    const inflight = deferred<typeof okTestResult>();
    const transport = createFakeTransport({
      reflectStatus: async () => makeReflectStatus({ state: { state: "awaiting_consent" } }),
      reflectEngines: async () => {
        engineLoads += 1;
        return makeApiCatalog({ json_schema: schema });
      },
      testReflectEngine: async () => inflight.promise,
    });
    const user = userEvent.setup();

    render(<App transport={transport} initialOptions={reflectOptions} />);

    await user.click(await screen.findByRole("button", { name: "测试" }));
    await screen.findByText("正在测试…");

    // External config changes json_schema while test is in-flight, observed on focus reload
    schema = true;
    const loadsBefore = engineLoads;
    act(() => {
      window.dispatchEvent(new Event("focus"));
    });
    await waitFor(() => expect(engineLoads).toBeGreaterThan(loadsBefore));

    // Late test result returns with same engine_id -> MUST be invalidated!
    inflight.resolve(okTestResult);
    await screen.findByRole("button", { name: "测试" });
    expect(screen.queryByText(/测试成功/)).not.toBeInTheDocument();
    expect(screen.getByText(/配置改过了，请重新测试/)).toBeInTheDocument();
  });

  it("2c: local agent external program or model change clears old test result, unchanged reload preserves it", async () => {
    let program = "/usr/bin/claude";
    let model: string | null = "sonnet";
    let engineLoads = 0;

    const transport = createFakeTransport({
      reflectStatus: async () => makeReflectStatus({ state: { state: "awaiting_consent" } }),
      reflectEngines: async () => {
        engineLoads += 1;
        return makeReflectEngines({
          config: {
            state: "enabled",
            reason: null,
            reason_message: null,
            sources: { claude_code: "claude-code", codex: null, antigravity: null },
          },
          agents: [
            {
              kind: "claude-code",
              detected: program,
              configured: {
                name: "claude-code",
                program,
                engine_id: "same-agent-id",
                executable: true,
                model,
              },
            },
            { kind: "codex", detected: null, configured: null },
          ],
        });
      },
      testReflectEngine: async () => ({
        engine_name: "claude-code",
        engine_id: "same-agent-id",
        elapsed_ms: 420,
        proposals: 1,
        dropped: 0,
      }),
    });
    const user = userEvent.setup();

    render(<App transport={transport} initialOptions={reflectOptions} />);

    await user.click(await screen.findByRole("button", { name: "测试" }));
    expect(await screen.findByText(/测试成功/)).toBeInTheDocument();

    // Unchanged reload preserves result
    const beforeSame = engineLoads;
    act(() => {
      window.dispatchEvent(new Event("focus"));
    });
    await waitFor(() => expect(engineLoads).toBeGreaterThan(beforeSame));
    expect(screen.getByText(/测试成功/)).toBeInTheDocument();

    // External program path change clears result
    program = "/opt/homebrew/bin/claude";
    const beforeProgram = engineLoads;
    act(() => {
      window.dispatchEvent(new Event("focus"));
    });
    await waitFor(() => expect(engineLoads).toBeGreaterThan(beforeProgram));
    await waitFor(() => {
      expect(screen.queryByText(/测试成功/)).not.toBeInTheDocument();
    });

    // Re-test -> external model change clears result
    await user.click(screen.getByRole("button", { name: "测试" }));
    expect(await screen.findByText(/测试成功/)).toBeInTheDocument();

    model = "opus";
    const beforeModel = engineLoads;
    act(() => {
      window.dispatchEvent(new Event("focus"));
    });
    await waitFor(() => expect(engineLoads).toBeGreaterThan(beforeModel));
    await waitFor(() => {
      expect(screen.queryByText(/测试成功/)).not.toBeInTheDocument();
    });
  });
});

describe("R2 UI fix2: cannot restart test while cancel is in-flight & scoped cancel", () => {
  it("3a: disables 测试 button until cancelReflectTest resolves, then allows starting a second test", async () => {
    const first = deferred<typeof okTestResult>();
    const second = deferred<typeof okTestResult>();
    const cancel = deferred<{ state: "idle" }>();
    let calls = 0;

    const transport = createFakeTransport({
      reflectStatus: async () => makeReflectStatus({ state: { state: "awaiting_consent" } }),
      reflectEngines: async () => makeApiCatalog(),
      testReflectEngine: async () => (++calls === 1 ? first.promise : second.promise),
      cancelReflectTest: async () => cancel.promise,
    });
    const user = userEvent.setup();

    render(<App transport={transport} initialOptions={reflectOptions} />);

    await user.click(await screen.findByRole("button", { name: "测试" }));
    await user.click(await screen.findByRole("button", { name: "取消测试" }));

    // First test rejects with cancelled BEFORE cancelReflectTest resolves
    first.reject(appErr("invalid_request", "已取消测试", "reflect_test_cancelled"));

    // "测试" button MUST remain disabled until cancelReflectTest finishes!
    const nextBtn = await screen.findByRole("button", { name: "测试" });
    expect(nextBtn).toBeDisabled();
    await user.click(nextBtn);
    expect(calls).toBe(1);

    // Once cancel finishes, "测试" re-enables and can start test #2 cleanly
    cancel.resolve({ state: "idle" });
    await waitFor(() => {
      expect(screen.getByRole("button", { name: "测试" })).toBeEnabled();
    });

    await user.click(screen.getByRole("button", { name: "测试" }));
    expect(calls).toBe(2);
    expect(await screen.findByText("正在测试…")).toBeInTheDocument();

    second.resolve(okTestResult);
    expect(await screen.findByText(/测试成功/)).toBeInTheDocument();
  });

  it("3b: late cancel reply only applies to its targeted test sequence and cannot clear a newer test", () => {
    expect(
      shouldApplyReflectTestCancel({
        targetSeq: 1,
        currentSeq: 1,
        targetEngineName: "api",
        currentEngineName: "api",
      }),
    ).toBe(true);

    // A newer test (seq 2) has already started: cancel for seq 1 MUST NOT apply!
    expect(
      shouldApplyReflectTestCancel({
        targetSeq: 1,
        currentSeq: 2,
        targetEngineName: "api",
        currentEngineName: "api",
      }),
    ).toBe(false);

    // Target test (seq 1) already ended cleanly on its own (currentSeq null): cancel reply is a no-op!
    expect(
      shouldApplyReflectTestCancel({
        targetSeq: 1,
        currentSeq: null,
        targetEngineName: "api",
        currentEngineName: null,
      }),
    ).toBe(false);

    // Recovered test (targetSeq null): applies when still running that engine, ignored if a new local test started
    expect(
      shouldApplyReflectTestCancel({
        targetSeq: null,
        currentSeq: null,
        targetEngineName: "api",
        currentEngineName: "api",
      }),
    ).toBe(true);
    expect(
      shouldApplyReflectTestCancel({
        targetSeq: null,
        currentSeq: 2,
        targetEngineName: "api",
        currentEngineName: "api",
      }),
    ).toBe(false);
  });
});

describe("R2 UI fix4: unconfirmed reload wording and config_busy translation", () => {
  it.each(["failed", "outdated"] as const)(
    "saving with %s warns that new config is not yet confirmed applied and old key is retained",
    async (daemon) => {
      const transport = createFakeTransport({
        reflectStatus: async () => makeReflectStatus({ state: { state: "awaiting_consent" } }),
        reflectEngines: async () => makeApiCatalog({ key: "ready" }),
        saveReflectApi: async (input) => ({
          api: {
            ...baseApi,
            key: "ready",
            base_url: input.base_url,
            host: "next.example",
          },
          daemon,
          old_key_retained: true,
        }),
      });
      const user = userEvent.setup();
      render(<App transport={transport} initialOptions={reflectOptions} />);
      await user.click(await screen.findByRole("button", { name: "编辑" }));
      const url = await screen.findByDisplayValue(baseApi.base_url);
      await user.clear(url);
      await user.type(url, "https://next.example/v1");
      await user.type(screen.getByLabelText(/密钥/), "fixture-new");
      await user.click(screen.getByRole("button", { name: "保存" }));
      const message = await screen.findByText(/原来的密钥文件先留着/);
      expect(message.textContent).toContain("已保存");
      expect(message.textContent).toContain("暂未确认新配置已生效");
      expect(message.textContent).toContain(daemon === "failed" ? "请刷新核对" : "请先更新 silt");
    },
  );

  it("translates config_busy into a plain Chinese message", () => {
    expect(translateReflectErrorCode("config_busy")).toContain("正在修改配置或密钥");
  });
});
