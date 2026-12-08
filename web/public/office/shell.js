// Page shell: sets <html data-tod> by the viewer's local hour (05–10 morning, 10–17 day, else night).
// 放在 <head> 里同步执行，先定时段再画，避免闪。?tod=morning|day|night 只用于预览。
(() => {
  const q = new URLSearchParams(location.search).get('tod');
  let tod = /^(morning|day|night)$/.test(q || '') ? q : null;
  if (!tod) {
    const h = new Date().getHours();
    tod = h >= 5 && h < 10 ? 'morning' : h >= 10 && h < 17 ? 'day' : 'night';
  }
  document.documentElement.dataset.tod = tod;
  const m = document.querySelector('meta[name="theme-color"]');
  if (m) m.content = tod === 'night' ? '#12142A' : tod === 'morning' ? '#F6EFE6' : '#F6F1E8';
})();
