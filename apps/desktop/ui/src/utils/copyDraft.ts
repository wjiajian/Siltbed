/** Copies an unsaved draft body, telling the user to copy by hand when the clipboard is unavailable. */
export function copyDraftText(
  text: string,
  onToast: (message: string, severity: "success" | "warning") => void,
): void {
  if (
    typeof navigator === "undefined" ||
    !navigator.clipboard ||
    typeof navigator.clipboard.writeText !== "function"
  ) {
    onToast("当前环境不支持自动复制，请手动选择草稿复制。", "warning");
    return;
  }
  void navigator.clipboard
    .writeText(text)
    .then(() => onToast("已复制草稿正文。", "success"))
    .catch(() => onToast("未能自动复制，请手动选择草稿复制。", "warning"));
}
