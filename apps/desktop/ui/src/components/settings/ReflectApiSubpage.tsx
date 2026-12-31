import { useMemo, useRef, useState } from "react";
import type { ReflectApiEngineView, SaveReflectApiInput } from "../../bindings";
import type { SaveReflectApiOutcome } from "../../hooks/useReflectData";
import {
  mapReflectApiErrorToField,
  translateReflectErrorCode,
  validateReflectApiFormLocal,
  type ReflectApiFormErrors,
} from "../../utils/reflectFormat";
import type { ReflectApiFormDraft } from "../../utils/settingsDraft";
import { isOriginChanged } from "../../utils/settingsFormat";
import { Icon } from "../Icon";

interface ReflectApiSubpageProps {
  draft: ReflectApiFormDraft;
  existingApi: ReflectApiEngineView | null;
  busy: boolean;
  onDraftChange(next: ReflectApiFormDraft): void;
  onClearDraft(): void;
  onSaveApi(input: SaveReflectApiInput): Promise<SaveReflectApiOutcome>;
  onClose(): void;
}

export function ReflectApiSubpage({
  draft,
  existingApi,
  busy,
  onDraftChange,
  onClearDraft,
  onSaveApi,
  onClose,
}: ReflectApiSubpageProps) {
  // Strictly uncontrolled password input: NEVER enters React state, drafts, or logs (§11.3, §18.3).
  const keyInputRef = useRef<HTMLInputElement | null>(null);
  const [formErrors, setFormErrors] = useState<ReflectApiFormErrors>({});

  const originChanged = useMemo(() => {
    if (!existingApi || existingApi.key === "none") return false;
    return isOriginChanged(existingApi.base_url, draft.baseUrl);
  }, [draft.baseUrl, existingApi]);

  const handleSubmit = async (e: React.FormEvent) => {
    e.preventDefault();
    if (busy) return;

    // Read uncontrolled key ONCE and clear DOM input immediately regardless of outcome (§18.3).
    const rawKey = keyInputRef.current ? keyInputRef.current.value : "";
    if (keyInputRef.current) {
      keyInputRef.current.value = "";
    }
    const trimmedKey = rawKey.replace(/[\r\n]+$/g, "");
    const hasKeyInput = trimmedKey.length > 0;

    const localErrors = validateReflectApiFormLocal(draft, {
      existingApi,
      hasKeyInput,
    });
    if (Object.keys(localErrors).length > 0) {
      setFormErrors(localErrors);
      return;
    }

    setFormErrors({});
    const outcome = await onSaveApi({
      name: draft.name,
      expected_engine_id: draft.expectedEngineId,
      base_url: draft.baseUrl.trim(),
      model: draft.model.trim(),
      json_schema: draft.jsonSchema,
      api_key: hasKeyInput ? trimmedKey : null,
    });

    if (outcome.ok) {
      onClearDraft();
      onClose();
    } else if (outcome.error && outcome.error.kind !== "presence_cancelled") {
      const field = mapReflectApiErrorToField(outcome.error.code);
      const message = outcome.error.code
        ? translateReflectErrorCode(outcome.error.code, outcome.error.message)
        : outcome.error.message;
      setFormErrors({ [field]: message });
    }
  };

  const handleCancel = () => {
    if (keyInputRef.current) {
      keyInputRef.current.value = "";
    }
    onClearDraft();
    setFormErrors({});
    onClose();
  };

  const handleBack = () => {
    if (keyInputRef.current) {
      keyInputRef.current.value = "";
    }
    // Preserve non-secret draft in App memory when navigating back (§18.3).
    onClose();
  };

  const isEditing = draft.name !== null;

  return (
    <div className="settings-section-stack">
      <div className="settings-wizard-head">
        <button
          type="button"
          className="btn btn-subtle settings-wizard-back"
          disabled={busy}
          onClick={handleBack}
        >
          <Icon name="arrow_left" size={16} />
          <span>后台整理</span>
        </button>
        <h2 className="settings-title">{isEditing ? "编辑自定义接口" : "添加自定义接口"}</h2>
      </div>

      <form
        className="settings-section-stack"
        onSubmit={(e) => void handleSubmit(e)}
        noValidate
      >
        <div className="settings-card settings-form-card">
          {formErrors.form && (
            <div className="settings-warn-box" role="alert">
              <Icon name="warning" />
              <p>{formErrors.form}</p>
            </div>
          )}

          <div className="settings-form-row">
            <label className="settings-field">
              <span className="settings-field-label">接口地址</span>
              <input
                className="text-input"
                type="text"
                value={draft.baseUrl}
                autoComplete="off"
                spellCheck={false}
                disabled={busy}
                aria-invalid={Boolean(formErrors.base_url)}
                onChange={(e) => {
                  onDraftChange({ ...draft, baseUrl: e.target.value });
                  if (formErrors.base_url || formErrors.api_key) {
                    setFormErrors((prev) => ({
                      ...prev,
                      base_url: undefined,
                      api_key: undefined,
                    }));
                  }
                }}
              />
              <span className="muted">要用 https，本机地址除外</span>
              {formErrors.base_url && (
                <span className="settings-field-error" role="alert">
                  {formErrors.base_url}
                </span>
              )}
            </label>

            <label className="settings-field">
              <span className="settings-field-label">模型名称</span>
              <input
                className="text-input"
                type="text"
                value={draft.model}
                autoComplete="off"
                spellCheck={false}
                disabled={busy}
                aria-invalid={Boolean(formErrors.model)}
                onChange={(e) => {
                  onDraftChange({ ...draft, model: e.target.value });
                  if (formErrors.model) {
                    setFormErrors((prev) => ({ ...prev, model: undefined }));
                  }
                }}
              />
              {formErrors.model && (
                <span className="settings-field-error" role="alert">
                  {formErrors.model}
                </span>
              )}
            </label>
          </div>

          <div className="settings-form-row">
            <label className="reflect-checkbox-field">
              <input
                className="settings-checkbox"
                type="checkbox"
                checked={draft.jsonSchema}
                disabled={busy}
                onChange={(e) => onDraftChange({ ...draft, jsonSchema: e.target.checked })}
              />
              <span className="settings-row-main">
                <span className="settings-field-label">支持限定返回格式</span>
                <span className="muted">
                  服务支持按指定 JSON 结构回答时勾选；不确定可不勾。
                </span>
              </span>
            </label>
          </div>

          <div className="settings-form-row">
            <label className="settings-field">
              <span className="settings-field-label">
                {existingApi && existingApi.key !== "none"
                  ? originChanged
                    ? "密钥（换了主机，必填）"
                    : "密钥（可不填）"
                  : "密钥（可不填）"}
              </span>
              <input
                ref={keyInputRef}
                className="text-input"
                type="password"
                defaultValue=""
                autoComplete="off"
                autoCorrect="off"
                autoCapitalize="off"
                spellCheck={false}
                disabled={busy}
                placeholder={
                  existingApi && existingApi.key !== "none"
                    ? originChanged
                      ? "换了主机，请重新输入密钥"
                      : "已保存，留空就不改"
                    : ""
                }
                aria-invalid={Boolean(formErrors.api_key)}
              />
              {existingApi && existingApi.key !== "none" ? (
                originChanged ? (
                  <span className="settings-inline-warn">
                    <Icon name="warning" size={16} className="notice-icon-warn" />
                    <span>换了主机，请重新输入密钥</span>
                  </span>
                ) : (
                  <span className="muted">已保存，留空就不改；单独存放，以后不再显示</span>
                )
              ) : (
                <span className="muted">本机服务可不填；单独存放，以后不再显示，也不进备份</span>
              )}
              {formErrors.api_key && (
                <span className="settings-field-error" role="alert">
                  {formErrors.api_key}
                </span>
              )}
            </label>
          </div>
        </div>

        <div className="settings-wizard-actions">
          <button type="submit" className="btn btn-primary" disabled={busy}>
            保存
          </button>
          <button type="button" className="btn" disabled={busy} onClick={handleCancel}>
            取消
          </button>
          <p className="muted settings-wizard-hint">这一步只保存配置，不联网</p>
        </div>
      </form>
    </div>
  );
}
