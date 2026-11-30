try {
  document.documentElement.dataset.theme =
    localStorage.getItem("wms-theme") === "light" ? "light" : "dark";
} catch {
  document.documentElement.dataset.theme = "dark";
}
