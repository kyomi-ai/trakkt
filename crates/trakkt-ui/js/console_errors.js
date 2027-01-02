// SPDX-License-Identifier: AGPL-3.0-or-later

// Console error capture for feedback reports.

const MAX_ERRORS = 10;
let consoleErrors = [];
let initialized = false;

export function initInterceptor() {
    if (initialized) return;
    const orig = console.error;
    console.error = function(...args) {
        const message = args.map(a => {
            if (a instanceof Error) return `${a.name}: ${a.message}`;
            if (typeof a === 'object') {
                try { return JSON.stringify(a); } catch { return String(a); }
            }
            return String(a);
        }).join(' ');
        consoleErrors.push({
            level: 'error',
            message,
            timestamp: new Date().toISOString(),
        });
        if (consoleErrors.length > MAX_ERRORS) consoleErrors.shift();
        orig.apply(console, args);
    };
    initialized = true;
}

export function getConsoleErrors() {
    return JSON.stringify(consoleErrors);
}

export function clearContext() {
    consoleErrors = [];
}
