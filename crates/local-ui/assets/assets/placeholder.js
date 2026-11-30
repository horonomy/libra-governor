// Placeholder: moves the per-run token from the URL fragment to
// sessionStorage and strips it from the address bar (ADR-0028 D2).
(function () {
  var m = /^#t=([0-9a-f]{64})$/.exec(location.hash);
  if (m) {
    sessionStorage.setItem("libra-token", m[1]);
    history.replaceState(null, "", location.pathname);
  }
})();
