import type { AppError, AppErrorKind } from "../bindings";

const APP_ERROR_KINDS: ReadonlySet<string> = new Set<AppErrorKind>([
  "not_installed",
  "daemon_unavailable",
  "client_outdated",
  "daemon_outdated",
  "route_not_found",
  "presence_required",
  "presence_cancelled",
  "presence_unavailable",
  "invalid_request",
  "daemon_error",
  "outcome_unknown",
]);

export function assertNever(value: never): never {
  throw new Error(`Unexpected variant: ${JSON.stringify(value)}`);
}

export function isAppError(value: unknown): value is AppError {
  if (typeof value !== "object" || value === null) {
    return false;
  }
  const obj = value as Record<string, unknown>;
  return (
    typeof obj["kind"] === "string" &&
    APP_ERROR_KINDS.has(obj["kind"]) &&
    typeof obj["message"] === "string"
  );
}

export function toReadError(value: unknown): AppError {
  if (isAppError(value)) {
    return value;
  }
  return {
    kind: "daemon_unavailable",
    message: "读取失败，暂时无法连接到后台服务。",
    code: null,
  };
}

/**
 * Convert an error thrown by a mutation IPC call into a structured `AppError` (§12.4, Blocking #12).
 *
 * Any unstructured rejection (e.g. IPC response dropped or plain JS Error) MUST be treated as
 * `outcome_unknown` — never downgraded to `daemon_unavailable` — because the mutation may have
 * already been sent to the daemon.
 */
export function toMutationError(value: unknown): AppError {
  if (isAppError(value)) {
    return value;
  }
  return {
    kind: "outcome_unknown",
    message:
      "改动请求已发出，但没有收到完整回复，操作结果未知。系统不会自动重发，请刷新核对当前状态。",
    code: null,
  };
}

export const toAppError = toReadError;

export function isMemoryChangedError(err: AppError): boolean {
  return err.code === "memory_changed";
}

export function isConnectionOrProtocolError(err: AppError): boolean {
  return (
    err.kind === "not_installed" ||
    err.kind === "daemon_unavailable" ||
    err.kind === "client_outdated" ||
    err.kind === "daemon_outdated"
  );
}

export interface ErrorPresentation {
  title: string;
  body: string;
  requiresRefresh: boolean;
  isConnectionBlock: boolean;
  isRouteMissing: boolean;
  isPresenceGate: boolean;
  isOutcomeUnknown: boolean;
}

export function presentAppError(err: AppError): ErrorPresentation {
  if (isMemoryChangedError(err)) {
    return {
      title: "内容刚刚发生变化",
      body: "这条记忆刚才被改过，已为你重新读取最新内容，请核对后再操作。",
      requiresRefresh: true,
      isConnectionBlock: false,
      isRouteMissing: false,
      isPresenceGate: false,
      isOutcomeUnknown: false,
    };
  }

  switch (err.kind) {
    case "not_installed":
      return {
        title: "尚未安装后台服务",
        body: "请先在终端运行 `silt setup` 完成安装，然后再回到这里重新检查。",
        requiresRefresh: false,
        isConnectionBlock: true,
        isRouteMissing: false,
        isPresenceGate: false,
        isOutcomeUnknown: false,
      };
    case "daemon_unavailable":
      return {
        title: "连不上后台服务",
        body: "暂时无法连接到 Siltbed 后台服务，请稍后重试或检查服务状态。",
        requiresRefresh: false,
        isConnectionBlock: true,
        isRouteMissing: false,
        isPresenceGate: false,
        isOutcomeUnknown: false,
      };
    case "client_outdated":
      return {
        title: "客户端版本较旧",
        body: "后台服务的协议版本更新，请更新 Siltbed 客户端后再打开。",
        requiresRefresh: false,
        isConnectionBlock: true,
        isRouteMissing: false,
        isPresenceGate: false,
        isOutcomeUnknown: false,
      };
    case "daemon_outdated":
      return {
        title: "后台服务版本较旧",
        body: "请先在终端运行 `silt setup` 更新后台服务，再重新打开客户端。",
        requiresRefresh: false,
        isConnectionBlock: true,
        isRouteMissing: false,
        isPresenceGate: false,
        isOutcomeUnknown: false,
      };
    case "route_not_found":
      return {
        title: "当前页面需要更新后台服务",
        body: "后台服务缺少这一页所需的接口。请先运行 `silt setup` 更新，其他页面仍可正常使用。",
        requiresRefresh: false,
        isConnectionBlock: false,
        isRouteMissing: true,
        isPresenceGate: false,
        isOutcomeUnknown: false,
      };
    case "presence_required":
      return {
        title: "需要先完成验证",
        body: "已开启「读取要在终端里」保护，请先通过系统身份验证再查看内容。",
        requiresRefresh: false,
        isConnectionBlock: false,
        isRouteMissing: false,
        isPresenceGate: true,
        isOutcomeUnknown: false,
      };
    case "presence_cancelled":
      return {
        title: "已取消验证",
        body: "未完成身份验证，没有做任何改动。",
        requiresRefresh: false,
        isConnectionBlock: false,
        isRouteMissing: false,
        isPresenceGate: false,
        isOutcomeUnknown: false,
      };
    case "presence_unavailable":
      return {
        title: "无法使用系统验证",
        body: "当前设备或账户无法完成系统身份验证（例如未设置登录密码），无法执行改动。",
        requiresRefresh: false,
        isConnectionBlock: false,
        isRouteMissing: false,
        isPresenceGate: false,
        isOutcomeUnknown: false,
      };
    case "invalid_request":
      return {
        title: "输入不符合要求",
        body: err.message,
        requiresRefresh: false,
        isConnectionBlock: false,
        isRouteMissing: false,
        isPresenceGate: false,
        isOutcomeUnknown: false,
      };
    case "daemon_error":
      return {
        title: "未能完成操作",
        body: err.message,
        requiresRefresh: false,
        isConnectionBlock: false,
        isRouteMissing: false,
        isPresenceGate: false,
        isOutcomeUnknown: false,
      };
    case "outcome_unknown":
      return {
        title: "不知道有没有成功",
        body: "改动请求已发出，但没有收到完整回复。系统不会自动重试，请刷新后自己核对结果。",
        requiresRefresh: true,
        isConnectionBlock: false,
        isRouteMissing: false,
        isPresenceGate: false,
        isOutcomeUnknown: true,
      };
    default:
      return assertNever(err.kind);
  }
}
