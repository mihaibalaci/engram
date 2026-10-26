// /device: describe a pending device code and approve or deny it (design §8.7).
// Every server string is inserted with textContent; the decision is a CSRF-protected POST.
"use strict";

const $ = (id) => document.getElementById(id);

function say(text) {
  $("status").textContent = text;
}

async function csrfToken() {
  const r = await fetch("/api/v1/ui/me", { credentials: "same-origin" });
  if (!r.ok) throw new Error("not signed in");
  return (await r.json()).csrf;
}

async function lookup(code) {
  $("request").hidden = true;
  const r = await fetch("/api/v1/ui/device/" + encodeURIComponent(code), { credentials: "same-origin" });
  if (r.status === 404) return say("No pending request has that code. Check it, or run engram login again.");
  if (r.status === 429) return say("Too many lookups. Wait a few minutes and try again.");
  if (r.status === 403) return say("Your account cannot approve devices.");
  if (!r.ok) return say("The server could not look up the code (HTTP " + r.status + ").");
  const d = await r.json();
  $("r-code").textContent = d.user_code;
  $("r-name").textContent = d.device_name;
  $("r-version").textContent = d.client_version;
  $("r-time").textContent = new Date(d.requested_at / 1000).toLocaleString();
  $("r-ip").textContent = d.requested_ip || "unknown";
  $("request").hidden = false;
  say("");
}

async function decide(decision) {
  const code = $("r-code").textContent;
  const r = await fetch("/api/v1/ui/device/decision", {
    method: "POST",
    credentials: "same-origin",
    headers: { "Content-Type": "application/json", "X-Engram-CSRF": await csrfToken() },
    body: JSON.stringify({ user_code: code, decision }),
  });
  $("request").hidden = true;
  if (r.ok) {
    say(decision === "approve" ? "Approved. The laptop finishes signing in within a few seconds." : "Denied.");
  } else if (r.status === 404) {
    say("That request is no longer pending.");
  } else {
    say("The decision failed (HTTP " + r.status + ").");
  }
}

document.addEventListener("DOMContentLoaded", () => {
  const params = new URLSearchParams(window.location.search);
  const code = params.get("code");
  if (code) {
    $("code").value = code;
    lookup(code);
  }
  $("lookup").addEventListener("submit", (e) => {
    e.preventDefault();
    lookup($("code").value.trim());
  });
  $("approve").addEventListener("click", () => decide("approve"));
  $("deny").addEventListener("click", () => decide("deny"));
});
