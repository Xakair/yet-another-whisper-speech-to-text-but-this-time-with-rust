const { contextBridge, ipcRenderer } = require("electron");

contextBridge.exposeInMainWorld("speakerss", {
  onToggle: (callback) => ipcRenderer.on("toggle", () => callback()),
  setStatus: (state) => ipcRenderer.send("status", state),
  deliver: (text, mode) => ipcRenderer.send("deliver", text, mode),
  setHotkey: (accelerator) => ipcRenderer.invoke("set-hotkey", accelerator),
});
