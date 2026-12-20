"use strict";

const el = id => document.getElementById(id);
const invoke = (command, args) => window.__TAURI__.core.invoke(command, args);
const formatter = new Intl.DateTimeFormat(undefined, { dateStyle: "medium", timeStyle: "short" });
const resetFormatter = new Intl.DateTimeFormat(undefined, { dateStyle: "medium", timeStyle: "medium" });
const macos = /Mac/.test(navigator.platform);
const marker = macos ? "상단바" : "트레이";
const windows = /Win/.test(navigator.platform);
const minutesPerWeek = 7 * 24 * 60;
let weeklyCountdownTimer;
let reading = false;
let dirty = false;
let savingMode = false;
let lastPosts;
let selected;
let latest;
const form = (id, name) => el(id).elements.namedItem(name);
const edit = fields => action("manage_account", { edit: fields });
const usageScreens = {
  claude: ["Claude 사용량 열기", "Claude Desktop 또는 웹에서 설정 → 사용량을 확인하세요. 화면의 비율은 사용한 양입니다."],
  antigravity: ["Antigravity 열기", "왼쪽 아래 Settings → 전역 Models 또는 모델 선택기 → View Usage에서 남은 비율을 확인하세요."],
  geminiApp: ["Gemini 열기", "Gemini에서 설정 → 사용량 한도를 확인하세요. Antigravity 모델 한도와는 별개입니다."],
};

function displayedRemaining(profile) {
  if (profile.product !== "codex" && !profile.matched) return null;
  return profile.view.rows.find(row => row.representative)?.remaining;
}

function time(value, fallback, format = formatter) {
  if (value == null) return fallback;
  const date = new Date(typeof value === "number" ? value * 1000 : value);
  return Number.isFinite(date.getTime()) ? format.format(date) : fallback;
}

function duration(minutes) {
  if (!minutes) return "";
  if (minutes % 1440 === 0) return ` ${minutes / 1440}일`;
  if (minutes % 60 === 0) return ` ${minutes / 60}시간`;
  return ` ${minutes}분`;
}

function updateWeeklyCountdowns() {
  clearTimeout(weeklyCountdownTimer);
  if (document.hidden || el("detail").hidden) return;
  const now = Date.now();
  let nextUpdate = Infinity;
  for (const line of el("rows").querySelectorAll("[data-weekly-reset]")) {
    const remainingMs = Number(line.dataset.weeklyReset) * 1000 - now;
    if (remainingMs <= 0) {
      line.textContent = "리셋 예정 시각 지남";
      continue;
    }
    const days = remainingMs / 86_400_000;
    const percent = Math.min(100, remainingMs / (minutesPerWeek * 60_000) * 100);
    const daysText = days < 0.05 ? "0.1일 미만" : `${days.toFixed(1)}일`;
    const percentText = percent < 0.05 ? "0.1% 미만" : `${percent.toFixed(1)}%`;
    line.textContent = `리셋까지 ${daysText} · 주기의 ${percentText} 남음`;
    nextUpdate = Math.min(nextUpdate, remainingMs, 60_000);
  }
  if (Number.isFinite(nextUpdate)) weeklyCountdownTimer = setTimeout(updateWeeklyCountdowns, nextUpdate);
}

function slotLabel(codex, slot) {
  if (codex) return slot === "primary" ? "기본" : "보조";
  if (slot === "agyUsage") return "공식 CLI /usage";
  if (slot === "thirdParty") return "제3자 모델 · 대표 제외";
  return "상태줄";
}

function friendlyBucketName(product, name) {
  if (product !== "antigravity") return name;
  const lower = name.toLowerCase();
  if (lower === "gemini") return `Gemini · 기본 한도 (${name})`;
  if (lower.endsWith("gemini-5h") || lower === "gemini_5h") return `Gemini · 5시간 한도 (${name})`;
  if (lower.endsWith("gemini-weekly") || lower === "gemini_weekly") return `Gemini · 주간 한도 (${name})`;
  if (lower.endsWith("gemini-daily") || lower === "gemini_daily") return `Gemini · 일일 한도 (${name})`;
  if (lower === "3p-weekly" || lower === "3p_weekly") return `제3자 모델 · 주간 한도 (${name})`;
  return name;
}

function renderProfile(profile, pins, accounts, googleCli, refreshMode) {
  const account = profile.view;
  const codex = profile.product === "codex";
  const antigravity = profile.product === "antigravity";
  const gemini = profile.product === "geminiApp";
  const directGoogle = antigravity && profile.googleMode === "directCli";
  const connected = Boolean(profile.connection);
  const official = el("official-usage");
  official.hidden = codex;
  if (
    official.dataset.account !== profile.id ||
    official.dataset.connection !== (profile.connection || "") ||
    official.dataset.mode !== (profile.googleMode || "")
  ) {
    const justConnectedStatusLine =
      official.dataset.account === profile.id &&
      connected &&
      !official.dataset.connection &&
      !directGoogle;
    official.dataset.account = profile.id;
    official.dataset.connection = profile.connection || "";
    official.dataset.mode = profile.googleMode || "";
    el("usage-error").hidden = true;
    el("usage-help").hidden = true;
    el("cli").open = justConnectedStatusLine;
    el("instructions").open = justConnectedStatusLine;
    for (const id of ["connect", "verify", "rename"]) el(id).reset();
  }
  if (!codex) {
    const [label, guide] = usageScreens[profile.product];
    el("open-usage").textContent = label;
    el("usage-guide").textContent = guide;
  }
  el("source").textContent = `${profile.source} · ${profile.alias}`;
  el("credit-detail").hidden = !codex;
  el("login").hidden = !codex;
  el("refresh").hidden = !codex && !connected;
  el("checked-detail").hidden = !codex && !connected;
  el("checked-label").textContent = codex ? "마지막 성공 · 공식 App Server"
    : directGoogle ? "마지막 한도 수신 · 공식 Antigravity CLI"
    : "마지막 한도 수신 · 공식 상태줄";
  el("min-interval-note").hidden = !(directGoogle && connected && refreshMode === "oneMinute");

  // One-click Google Antigravity onboarding & on-demand Terminal login controls
  const gDirect = el("google-direct");
  gDirect.hidden = !antigravity;
  if (antigravity) {
    const installed = Boolean(googleCli?.installed);
    const hasPending = Boolean(profile.pendingEmail);
    const installing = Boolean(account.installing);
    const signingIn = Boolean(account.signingIn);
    const directBound = directGoogle && connected;
    el("google-pair-hint").hidden = !connected;
    el("google-pair-hint").textContent =
      `${marker}: 왼쪽 위는 Gemini 5시간, 오른쪽 아래는 주간 잔량입니다. 확인되지 않은 한도는 —로 표시합니다.`;
    if (windows) el("install-google-path").textContent = "%LOCALAPPDATA%\\agy\\bin\\agy.exe";
    if (googleCli?.installUrl) {
      el("install-google-url").textContent = googleCli.installUrl;
    }

    el("google-pending").hidden = !hasPending;
    if (hasPending) {
      el("google-pending-text").textContent =
        `공식 Antigravity에 이미 로그인된 계정(${profile.pendingEmail})을 확인했습니다. 터미널 실행 없이 바로 연결할까요?`;
    }

    el("google-signing-in").hidden = !signingIn;
    const manualWrap = el("google-manual-wrap");
    manualWrap.hidden = !profile.manualLoginCommand;
    if (profile.manualLoginCommand && account.status.includes("실패")) {
      manualWrap.open = true;
    }
    el("google-manual-cmd").textContent = profile.manualLoginCommand || "";

    el("google-actions").hidden = hasPending || installing || signingIn;
    el("google-login").hidden = directBound;
    el("google-login").disabled = account.busy;
    let connectLabel = installed ? "Google 계정 연결" : "공식 CLI 자동 설치 및 Google 로그인";
    if (account.needsIdentity) connectLabel = "Google 계정 확인 다시 시도";
    if (account.busy) connectLabel = "Google 계정 확인 중…";
    el("google-login").textContent = connectLabel;
    el("install-google-cli").hidden = installed || directBound;
    el("google-switch").hidden = !directBound;
    el("google-switch").disabled = account.busy;
    el("google-disconnect").hidden = !directBound;
    el("google-disconnect").disabled = account.busy;

    const hint = el("google-idle-hint");
    hint.hidden = directBound;
    hint.textContent = account.needsIdentity
      ? "다시 로그인할 필요는 없습니다. 버튼을 누르면 Antigravity에서 계정과 잔량을 함께 확인합니다."
      : installed
      ? "로그인할 때만 터미널이 잠깐 열리며, 이미 로그인되어 있으면 터미널 없이 바로 연결됩니다. 평상시에는 상주 메모리를 쓰지 않습니다."
      : "클릭하면 공식 CLI를 자동 설치한 뒤 로그인할 때만 터미널을 잠깐 엽니다. 평상시에는 백그라운드 메모리를 차지하지 않습니다.";
    if (macos) {
      el("google-login").hidden = !installed;
      el("google-login").textContent = "연결 확인";
      el("copy-google-login").hidden = !installed || profile.googleReadHold === "unverifiedCli" || account.needsIdentity
        || (directBound && profile.googleReadHold !== "login");
      if (el("copy-google-login").hidden) el("google-copy-result").hidden = true;
      el("install-google-cli").hidden = true;
      el("google-switch").hidden = !directBound || !installed;
      el("other-google-login").hidden = true;
      hint.hidden = directBound && !profile.googleReadHold && !account.needsIdentity;
      if (!installed) {
        hint.textContent = "공식 설치 안내: https://antigravity.google/docs/getting-started/?tab=cli#download-and-install";
      } else if (profile.googleReadHold === "unverifiedCli") {
        hint.textContent = "이 앱은 설치된 CLI 버전의 자동 조회를 지원하지 않습니다. 다시 로그인할 필요 없이 공식 사용량 화면에서 확인할 수 있습니다.";
      } else if (account.needsIdentity) {
        hint.textContent = "이 응답에는 계정 정보가 없습니다. 공식 사용량 화면 또는 수동 상태줄에서 확인할 수 있습니다.";
      } else {
        hint.textContent = "이미 로그인했다면 연결 확인을 누르세요. 로그인이 필요할 때만 복사한 명령을 터미널에서 실행하세요.";
      }
    }
  }

  el("cli").hidden = codex || gemini;
  el("cli-summary").textContent = antigravity
    ? "고급: 터미널 상태줄 수동 연결 (선택)"
    : "CLI 상태줄로 자동 표시 (선택)";
  el("profile-label").hidden = profile.product !== "claude";
  el("email-label").hidden = profile.product !== "antigravity";
  form("connect", "email").disabled = profile.product !== "antigravity";
  el("instructions").hidden = !profile.command;

  const verify = el("verify");
  verify.hidden = !profile.candidate || profile.matched;
  const candidateKey = JSON.stringify([profile.id, profile.connection, profile.candidateSource, profile.candidate, profile.officialResetOptional]);
  if (verify.dataset.candidate !== candidateKey) {
    verify.dataset.candidate = candidateKey;
    verify.reset();
    el("verify-error").textContent = "";
  }
  el("verify-target").textContent = profile.candidate ? `대조할 한도: ${friendlyBucketName(profile.product, profile.candidate[1])}` : "";
  el("verify-guide").textContent = antigravity
    ? "공식 화면에서 이 한도의 잔량을 입력하고 현지 리셋 날짜와 시를 선택하세요. 실제 리셋 시각이 선택한 정각의 앞뒤 1시간 이내면 일치합니다. 5시간 리셋만 보이면 5시간 한도를 대표로 선택하세요."
    : "선택된 한도의 공식 사용률과 리셋 시각을 입력하세요.";
  if (profile.officialResetOptional) {
    el("verify-guide").textContent = "5시간 한도가 가득 찼습니다. 공식 화면의 잔량 100%만 확인해 입력하세요. 리셋 시각은 필요하지 않습니다.";
  }
  el("verify-percent").textContent = profile.product === "claude" ? "공식 화면의 사용률 (%)" : "공식 화면의 잔량 (%)";
  for (const name of ["resetDate", "resetHour", "resetAt"]) {
    const input = form("verify", name);
    const active = !profile.officialResetOptional && (antigravity ? name !== "resetAt" : name === "resetAt");
    input.disabled = !active;
    input.parentElement.hidden = !active;
  }
  el("verification").hidden = !connected;
  el("verification").textContent = profile.matched
    ? `대표 한도를 공식 값과 대조했습니다 (${profile.candidateSource === "agy-usage" ? "공식 agy /usage" : "공식 상태줄"}).`
    : !profile.candidate && profile.qaMatch
      ? "기존 대조 기록은 유지됩니다. 현재 표시 가능한 대표 한도를 기다리고 있습니다."
      : `공식 값 대조 전에는 ${marker}에 —를 표시합니다.`;
  el("collector").textContent = profile.command || "";
  el("launch").textContent = profile.launch || "";

  const slot = form("pin", "slot");
  const choices = [new Option("고정 안 함", "off")];
  for (let i = 0; i < Math.min(pins.length + 1, 3); i++) {
    const alias = accounts.find(p => p.id === pins[i])?.alias;
    choices.push(new Option(`${i + 1}번째${alias ? ` · ${alias}` : ""}${pins.length === 3 && !pins.includes(profile.id) ? " 교체" : ""}`, String(i)));
  }
  const pinsKey = JSON.stringify([profile.id, pins, choices.map(o => o.text)]);
  if (slot.dataset.key !== pinsKey) {
    slot.dataset.key = pinsKey;
    slot.replaceChildren(...choices);
    slot.value = pins.includes(profile.id) ? String(pins.indexOf(profile.id)) : "off";
  }

  const value = displayedRemaining(profile);
  el("remaining").textContent = value == null ? "—" : `${value}%`;
  const pending = connected && profile.candidate && !profile.matched;
  el("account-status").textContent = pending ? "공식 화면과 대조하기 전입니다." : account.status;

  const rows = account.rows.map(row => {
    const li = document.createElement("li");
    const slotText = slotLabel(codex, row.slot);
    const amount = row.remaining == null ? "정보 없음" : `${row.remaining}% 남음`;
    const displayName = friendlyBucketName(profile.product, row.name);
    const role = antigravity ? "대표 한도" : codex || profile.matched ? marker : pending ? "대조할 한도" : "대표 한도";
    const weekly = codex && row.minutes === minutesPerWeek;
    const period = weekly ? " 주간 한도" : duration(row.minutes);
    li.textContent = `${displayName} · ${slotText}${period} · ${amount}${row.representative ? ` [${role}]` : ""}`;
    const reset = document.createElement("small");
    reset.textContent = `다음 리셋: ${time(row.reset, "절대 시각 미제공", resetFormatter)}`;
    li.append(reset);
    if (weekly && Number.isFinite(row.reset)) {
      const countdown = document.createElement("small");
      countdown.dataset.weeklyReset = row.reset;
      li.append(countdown);
    }
    if (antigravity && row.slot !== "thirdParty") {
      const pick = document.createElement("button");
      pick.type = "button";
      pick.textContent = "대표 선택";
      pick.disabled = row.name === profile.bucket;
      pick.onclick = () => edit({ type: "bucket", id: profile.id, bucket: row.name });
      li.append(pick);
    }
    return li;
  });
  const topLevelRows = codex || directGoogle;
  el("rows").replaceChildren(...(topLevelRows ? rows : []));
  el("cli-rows").replaceChildren(...(topLevelRows ? [] : rows));

  const count = account.credits == null ? "정보 없음" : `${account.credits}개`;
  el("credits").textContent = count;
  const dates = account.creditExpiries.map(v => time(v, null)).filter(Boolean);
  const unknown = Math.max(account.credits ?? 0, account.creditExpiries.length) - dates.length;
  if (unknown > 0 && (dates.length || unknown > 1)) {
    dates.push(`정보 없음 (${unknown}개)`);
  }
  const lines = dates.map(date => {
    const line = document.createElement("span");
    line.textContent = date;
    return line;
  });
  el("credit-expiries").replaceChildren(...lines);
  el("account-checked").textContent = time(account.checked, "아직 없음");
  el("refresh").disabled = account.busy;
  el("refresh").textContent = !macos && account.needsIdentity ? "Google 계정 확인 다시 시도" : "새로고침";
  el("login").disabled = account.busy;
  el("login").textContent = account.signedIn ? "계정 전환" : "로그인";
  const checkingGoogle = directGoogle && account.busy && !connected;
  el("cancel").hidden = !(account.signingIn || account.installing || checkingGoogle);
  el("cancel").textContent = account.installing ? "설치 취소" : checkingGoogle && !account.signingIn ? "계정 확인 취소" : "로그인 취소";
}

function render(snapshot) {
  latest = snapshot;
  const { accounts, pins, news, refreshMode, accountError, googleCli } = snapshot;
  const profile = accounts.find(p => p.id === selected) || accounts[0];
  selected = profile?.id;
  el("accounts").replaceChildren(...accounts.map(p => {
    const li = document.createElement("li");
    const button = document.createElement("button");
    button.type = "button";
    const n = displayedRemaining(p);
    button.textContent = `${pins.includes(p.id) ? `${marker} ${pins.indexOf(p.id) + 1} · ` : ""}${p.source} · ${p.alias} · ${n == null ? "—" : `${n}%`}`;
    button.setAttribute("aria-pressed", String(p.id === selected));
    button.onclick = () => {
      selected = p.id;
      render(latest);
    };
    const remove = document.createElement("button");
    remove.type = "button";
    remove.textContent = "제거";
    remove.setAttribute("aria-label", `${p.source} · ${p.alias} 사용량 표시 제거`);
    remove.onclick = () => {
      const dialog = el("remove-account");
      el("remove-target").textContent = `${p.source} · ${p.alias}`;
      dialog.dataset.account = p.id;
      dialog.returnValue = "";
      dialog.showModal();
    };
    li.append(button, " ", remove);
    return li;
  }));
  if (accountError) el("error").textContent = accountError;
  el("no-accounts").hidden = Boolean(accounts.length || accountError);
  el("detail").hidden = !profile;
  if (profile) renderProfile(profile, pins, accounts, googleCli, refreshMode);
  updateWeeklyCountdowns();
  if (!savingMode) {
    el("refresh-mode").value = refreshMode;
    el("refresh-mode").disabled = false;
  }
  el("news-status").textContent = news.status;
  el("news-checked").textContent = time(news.checked, "아직 없음");
  const postsKey = JSON.stringify(news.posts);
  if (lastPosts !== postsKey) {
    el("posts").replaceChildren(...news.posts.map(({ title, link, created }) => {
      const li = document.createElement("li");
      const button = document.createElement("button");
      button.type = "button";
      button.textContent = `${title} · ${time(created, "게시 시각 정보 없음")} · 원문 열기`;
      button.onclick = () => action("open_post", { link });
      li.append(button);
      return li;
    }));
    lastPosts = postsKey;
  }
}

async function readState() {
  dirty = true;
  if (document.hidden || reading) return;
  reading = true;
  try {
    do {
      dirty = false;
      render(await invoke("state"));
    } while (dirty && !document.hidden);
  } catch {
    el("error").textContent = "앱 상태를 읽을 수 없습니다.";
  } finally {
    reading = false;
  }
}

async function action(command, args) {
  el("error").textContent = "";
  try {
    const result = await invoke(command, args);
    if (command === "manage_account" && args.edit.type === "add") selected = result;
    return true;
  } catch (error) {
    if (error === "INSTALL_CONFIRM_REQUIRED") {
      openInstallDialog(args.id, Boolean(args.transfer), Boolean(args.switchAccount));
      return false;
    }
    const verifying = command === "manage_account" && args.edit.type === "verify";
    el(verifying ? "verify-error" : "error").textContent = typeof error === "string" ? error : "요청을 완료하지 못했습니다.";
  }
}

function openInstallDialog(accountId, transfer, switchAccount) {
  const dialog = el("install-google");
  dialog.dataset.account = accountId;
  dialog.dataset.transfer = String(transfer);
  dialog.dataset.switchAccount = String(switchAccount);
  dialog.returnValue = "";
  dialog.showModal();
}

async function startGoogleConnect(accountId, transfer, switchAccount) {
  if (!macos && !latest?.googleCli?.installed) {
    openInstallDialog(accountId, transfer, switchAccount);
    return;
  }
  if (await action("google_connect", { id: accountId, transfer, switchAccount, allowInstall: false })) {
    await readState();
  }
}

for (const [id, command] of Object.entries({
  refresh: "refresh",
  login: "login",
  cancel: "cancel_login",
})) {
  el(id).onclick = async () => {
    if (await action(command, { id: selected })) await readState();
  };
}

el("install-google-cli").onclick = () => action("open_google_cli_install");
el("copy-google-login").onclick = async () => {
  const result = el("google-copy-result");
  result.hidden = true;
  if (await action("copy_google_login_command")) {
    result.textContent = "복사했습니다. 터미널에서 명령을 직접 실행한 뒤 연결을 확인하세요.";
    result.hidden = false;
  }
};
el("google-login").onclick = async () => {
  const owner = latest?.googleCli?.directOwnerId;
  if (owner && owner !== selected) {
    const dialog = el("transfer-google");
    el("transfer-target").textContent = `현재 직접 연결 계정: ${latest.googleCli.directOwnerAlias || ""}`;
    dialog.dataset.account = selected;
    dialog.returnValue = "";
    dialog.showModal();
    return;
  }
  await startGoogleConnect(selected, false, false);
};
el("google-switch").onclick = () => {
  const dialog = el("switch-google");
  if (macos) {
    el("switch-google-instructions").textContent =
      "터미널에서 agy를 직접 열고 /logout으로 기존 계정을 로그아웃한 뒤 새 계정으로 로그인하세요. 완료한 뒤 새 계정을 확인할 수 있습니다.";
    el("switch-google-confirm").textContent = "새 계정 연결 확인";
  }
  dialog.dataset.account = selected;
  dialog.returnValue = "";
  dialog.showModal();
};
el("google-disconnect").onclick = async () => {
  if (await edit({ type: "disconnect", id: selected })) await readState();
};
el("confirm-google-bind").onclick = async () => {
  if (await action("confirm_google_bind", { id: selected })) await readState();
};
el("other-google-login").onclick = async () => {
  await startGoogleConnect(selected, false, true);
};
el("cancel-google-pending").onclick = async () => {
  if (await action("cancel_login", { id: selected })) await readState();
};
el("confirm-google-login").onclick = async () => {
  if (await action("confirm_google_login", { id: selected })) await readState();
};

el("install-google").onclose = async event => {
  const dialog = event.currentTarget;
  if (
    dialog.returnValue === "install" &&
    await action("google_connect", {
      id: dialog.dataset.account,
      transfer: dialog.dataset.transfer === "true",
      switchAccount: dialog.dataset.switchAccount === "true",
      allowInstall: true,
    })
  ) {
    await readState();
  }
};
el("transfer-google").onclose = async event => {
  const dialog = event.currentTarget;
  if (dialog.returnValue === "transfer") {
    await startGoogleConnect(dialog.dataset.account, true, false);
  }
};
el("switch-google").onclose = async event => {
  const dialog = event.currentTarget;
  if (dialog.returnValue === "switch") {
    await startGoogleConnect(dialog.dataset.account, false, true);
  }
};

async function openUsage(guide) {
  const id = selected;
  const profile = latest.accounts.find(p => p.id === id);
  if (!profile) return;
  try {
    await invoke("open_usage", { product: profile.product, guide });
    if (selected === id) {
      el("usage-error").hidden = true;
      el("usage-help").hidden = true;
    }
  } catch (error) {
    if (selected !== id) return;
    el("usage-error").textContent = typeof error === "string" ? error : "공식 화면을 열지 못했습니다.";
    el("usage-error").hidden = false;
    el("usage-help").hidden = false;
  }
}
el("open-usage").onclick = () => openUsage(false);
el("usage-help").onclick = () => openUsage(true);
el("disconnect").onclick = async () => {
  if (await edit({ type: "disconnect", id: selected })) await readState();
};
el("remove-account").onclose = async event => {
  const dialog = event.currentTarget;
  if (dialog.returnValue === "remove" && await edit({ type: "remove", id: dialog.dataset.account })) {
    await readState();
  }
};
for (const [id, submit] of Object.entries({
  "add-account": f => edit({ type: "add", product: f.get("product"), alias: f.get("alias") }),
  rename: f => edit({ type: "rename", id: selected, alias: f.get("alias") }),
  connect: f => action("connect_profile", { id: selected, profileDir: f.get("profile") || null, email: f.get("email") || null, qa: f.has("qa") }),
  verify: f => {
    const profile = latest.accounts.find(p => p.id === selected);
    const percent = Number(f.get("percent"));
    const resetAt = f.has("resetDate")
      ? `${f.get("resetDate")}T${f.get("resetHour")}:00:00`
      : f.get("resetAt");
    return edit({
      type: "verify",
      id: selected,
      connection: profile.connection,
      candidate: profile.candidate,
      source: profile.candidateSource || null,
      percent: profile.product === "claude" ? 100 - percent : percent,
      reset: resetAt === null ? null : new Date(resetAt).getTime() / 1000,
    });
  },
  pin: f => {
    const ids = latest.pins.filter(id => id !== selected);
    const slot = f.get("slot");
    if (slot !== "off") ids.splice(Number(slot), ids.length === 3 ? 1 : 0, selected);
    return edit({ type: "pins", ids });
  },
})) el(id).onsubmit = async event => {
  event.preventDefault();
  const target = event.currentTarget;
  if (await submit(new FormData(target))) {
    if (id !== "pin") target.reset();
    await readState();
  }
};

el("refresh-mode").onchange = async event => {
  savingMode = true;
  event.target.disabled = true;
  try {
    await action("set_refresh_mode", { mode: event.target.value });
  } finally {
    savingMode = false;
    event.target.disabled = false;
    await readState();
  }
};

window.addEventListener("focus", readState);
document.addEventListener("visibilitychange", () => {
  updateWeeklyCountdowns();
  readState();
});
// Subscribe before the initial read so login and refresh completions cannot be missed.
window.__TAURI__.event.listen("state-changed", readState).then(readState).catch(() => {
  el("error").textContent = "상태 변경 알림을 받을 수 없습니다.";
  readState();
});
