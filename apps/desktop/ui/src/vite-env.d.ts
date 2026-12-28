/// <reference types="vite/client" />

declare const __SILTBED_MOCK_MODE__: boolean;

declare module "@app-transport" {
  import type { DesktopTransport } from "./api/types";
  export const desktopTransport: DesktopTransport;
}
