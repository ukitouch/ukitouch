import React from "react";
import ReactDOM from "react-dom/client";
import App from "./App";
import { ToastProvider } from "./components/Toast";
import { ConfirmProvider } from "./components/Confirm";
import { autoStartUsbListener } from "./core/transport/usb";
import { startSignaling } from "./core/transport/webrtc";
import { deviceStore } from "./core/devices";
import { activateExtensions } from "./extensions/registry";
import { loadInstalledExtensions } from "./extensions/loader";
import { loadBundledExtensions } from "./extensions";
import { invokeBack } from "./core/back";
import "./index.css";
import "./theme.css";

// Load extensions.
loadBundledExtensions()
  .then(loadInstalledExtensions)
  .then(activateExtensions)
  .catch((e) => console.error("[ext] load failed", e));

startSignaling().catch((e) => console.error("[sig] start failed", e));
void autoStartUsbListener();

// Android hardware back button.
(window as { __ukitouch_back?: () => boolean }).__ukitouch_back = invokeBack;
void deviceStore
  .init()
  .catch((err) => console.error("[devices] init failed:", err));

ReactDOM.createRoot(document.getElementById("root") as HTMLElement).render(
  <React.StrictMode>
    <ConfirmProvider>
      <ToastProvider>
        <App />
      </ToastProvider>
    </ConfirmProvider>
  </React.StrictMode>
);
