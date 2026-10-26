// /pending: Sign out. The CSP allows no inline script, so the page loads this file.
// It reads the CSRF token from /api/v1/ui/me (a route pending users may call) and posts the
// logout with it, then goes to /login. Without JavaScript the button does nothing and the
// session still expires on its own.
"use strict";

document.addEventListener("DOMContentLoaded", () => {
  const button = document.getElementById("signout");
  if (!button) return;
  button.addEventListener("click", async () => {
    button.disabled = true;
    try {
      const me = await fetch("/api/v1/ui/me", { credentials: "same-origin" });
      if (me.ok) {
        const { csrf } = await me.json();
        await fetch("/auth/logout", {
          method: "POST",
          credentials: "same-origin",
          headers: { "X-Engram-CSRF": csrf },
        });
      }
    } finally {
      window.location.assign("/login?error=signed_out");
    }
  });
});
