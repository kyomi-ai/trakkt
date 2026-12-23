// Detect theme before CSS loads — prevents flash of wrong theme.
// Reads trakkt-theme from localStorage (light|dark|system).
// Migrates old theme-preference key if present.
// Inlined by Trunk into index.html and by the server into the pages it
// renders itself (`trakkt_ui::THEME_INIT_SCRIPT`).
(function() {
    var d = document.documentElement;
    try {
        var stored = localStorage.getItem('trakkt-theme');
        if (!stored) {
            stored = localStorage.getItem('theme-preference');
            if (stored) {
                localStorage.setItem('trakkt-theme', stored);
                localStorage.removeItem('theme-preference');
            }
        }
        var isDark;
        if (stored === 'dark') {
            isDark = true;
        } else if (stored === 'light') {
            isDark = false;
        } else {
            isDark = matchMedia('(prefers-color-scheme:dark)').matches;
        }
        if (isDark) d.classList.add('dark');
        else d.classList.remove('dark');
    } catch(e) {}
})();
