"use strict";
(() => {
  const invoke = window.__TAURI__.core.invoke;
  const status = document.getElementById("tray-status");
  async function read() {
    const info = await invoke("diagnostic_status");
    document.getElementById("app-build").textContent = `빌드 ${info.build}`;
    status.textContent = !info.dataAvailable ? "계정 저장소를 열지 못했습니다."
      : info.trayError ? "메뉴 막대 항목을 만들지 못했습니다." : "메뉴 막대 항목 등록됨";
    if (info.trayError || !info.dataAvailable) status.closest("details").open = true;
  }
  for (const [id, command] of [["retry-tray", "retry_tray"], ["open-logs", "open_logs"], ["quit-app", "quit_app"]]) {
    document.getElementById(id).onclick = async () => {
      try { await invoke(command); if (command === "retry_tray") await read(); }
      catch (error) { status.textContent = String(error); }
    };
  }
  read().catch(() => { status.textContent = "진단 정보를 읽지 못했습니다."; });
})();
