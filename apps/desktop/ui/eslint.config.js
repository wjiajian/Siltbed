import js from "@eslint/js";
import globals from "globals";
import reactHooks from "eslint-plugin-react-hooks";
import tseslint from "typescript-eslint";

export default tseslint.config(
  { ignores: ["dist", "src/bindings", "src/icons/fluentIcons.ts"] },
  {
    extends: [js.configs.recommended, ...tseslint.configs.recommended],
    files: ["src/**/*.{ts,tsx}"],
    languageOptions: {
      ecmaVersion: 2023,
      globals: globals.browser,
    },
    plugins: {
      "react-hooks": reactHooks,
    },
    rules: {
      ...reactHooks.configs.recommended.rules,
      "no-eval": "error",
      "no-implied-eval": "error",
      "no-new-func": "error",
      "no-script-url": "error",
      "@typescript-eslint/no-unused-vars": [
        "error",
        { argsIgnorePattern: "^_", varsIgnorePattern: "^_" },
      ],
      "no-restricted-properties": [
        "error",
        {
          property: "innerHTML",
          message: "禁止使用 innerHTML，所有内容必须按纯文本显示。",
        },
        {
          property: "outerHTML",
          message: "禁止使用 outerHTML，所有内容必须按纯文本显示。",
        },
        {
          object: "document",
          property: "write",
          message: "禁止使用 document.write。",
        },
        {
          object: "document",
          property: "writeln",
          message: "禁止使用 document.writeln。",
        },
      ],
      "no-restricted-syntax": [
        "error",
        {
          selector: "JSXAttribute[name.name='dangerouslySetInnerHTML']",
          message: "禁止使用 dangerouslySetInnerHTML，所有内容必须按纯文本显示。",
        },
        {
          selector: "JSXAttribute[name.name='style']",
          message: "禁止使用 JSX 内联 style 属性，以免与严格 CSP (style-src 'self') 冲突；请使用外部 CSS 类或 CSSOM ref。",
        },
      ],
    },
  },
);
