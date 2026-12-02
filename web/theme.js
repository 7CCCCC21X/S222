// Applies the saved theme before first paint. Loaded as a classic script in <head>.
try {
  const saved = localStorage.getItem("theme");
  if (saved === "light" || saved === "dark") document.documentElement.dataset.theme = saved;
} catch (_) {
  // Storage is unavailable (private browsing): follow the system setting.
}
