
    const norm = (s) => (s || "").replace(/\s+/g, " ").trim().toLowerCase();
    const isNav = (el) => Boolean(el && el.closest && el.closest("ytcp-navigation-drawer, nav"));
    const isVisible = (el) => {
        let cur = el;
        while (cur) {
            if (cur.hasAttribute && (cur.hasAttribute("hidden") || cur.getAttribute("aria-hidden") === "true")) return false;
            if (cur.style && (cur.style.display === "none" || cur.style.visibility === "hidden")) return false;
            if (typeof getComputedStyle === "function" && cur.tagName && cur.tagName !== "HTML") {
                const cs = getComputedStyle(cur);
                if (cs && (cs.display === "none" || cs.visibility === "hidden")) return false;
            }
            cur = cur.parentElement;
        }
        if (el && typeof el.getClientRects === "function") {
            const rects = el.getClientRects();
            if (!rects || rects.length === 0) return false;
        }
        return Boolean(el);
    };
    const isWizardDialogVisible = (dlg) => {
        if (!dlg) return false;
        const inner = dlg.querySelector ? dlg.querySelector('tp-yt-paper-dialog#dialog, tp-yt-paper-dialog') : null;
        if (inner) return isVisible(inner);
        return isVisible(dlg);
    };
    const hasNonZeroRect = (el) => {
        if (!el) return false;
        if (typeof el.getBoundingClientRect !== "function") return true;
        const r = el.getBoundingClientRect();
        return Boolean(r && r.width > 0 && r.height > 0);
    };
    const isDisabled = (el) => {
        if (!el) return true;
        const host = el.closest ? el.closest("ytcp-button, tp-yt-paper-item, button") : null;
        for (const node of [el, host]) {
            if (!node) continue;
            if (node.disabled === true) return true;
            if (node.hasAttribute && (node.hasAttribute("disabled") || node.getAttribute("aria-disabled") === "true")) return true;
        }
        return false;
    };
    const isCheckedRadio = (el) => Boolean(
        el && (el.hasAttribute("checked") || el.getAttribute("aria-checked") === "true" || el.checked === true)
    );
    const isUsable = (el) => Boolean(el && !isNav(el) && isVisible(el) && !isDisabled(el));
    const midrollDialog = () => [...document.querySelectorAll('[role="dialog"], dialog, tp-yt-paper-dialog')]
        .find(el => isVisible(el) && (
            norm(el.getAttribute("aria-label")) === "mid-roll ad slots"
            || norm(document.getElementById?.(el.getAttribute("aria-labelledby"))?.textContent) === "mid-roll ad slots"
            || [...el.querySelectorAll('h1, h2, h3, [role="heading"]')]
                .some(heading => norm(heading.textContent) === "mid-roll ad slots" && isVisible(heading))
        ));
    const midrollsIneligible = () => {
        const dialog = document.querySelector("ytcp-uploads-dialog");
        if (!isWizardDialogVisible(dialog)) return false;
        return Array.from(dialog.querySelectorAll("*")).some(el =>
            norm(el.textContent) === "only videos longer than 8 minutes are eligible for mid-roll ads during video"
            && isVisible(el));
    };
    const isFilePickerReady = () => {
        const inputs = document.querySelectorAll(
            'ytcp-uploads-dialog input[type="file"][name="Filedata"], ytcp-uploads-file-picker input[type="file"], input[type="file"][name="Filedata"]'
        );
        for (const input of inputs) {
            const host = input.closest ? input.closest("ytcp-uploads-dialog, ytcp-uploads-file-picker") : null;
            if (!host || isVisible(host)) return true;
        }
        const picker = document.querySelector("ytcp-uploads-file-picker");
        return Boolean(picker && isVisible(picker));
    };
    const UPLOAD_MENU_LABELS = new Set(["upload videos", "上传视频"]);
    const clickUploadMenuItem = () => {
        const menus = document.querySelectorAll(
            "tp-yt-paper-dialog.ytcp-text-menu, ytcp-text-menu, tp-yt-paper-listbox.ytcp-text-menu, tp-yt-iron-dropdown"
        );
        for (const menu of menus) {
            if (isNav(menu) || !isVisible(menu)) continue;
            const byTestId = menu.querySelectorAll('[test-id="upload"], [test-id="upload-videos-menu-item"]');
            for (const item of byTestId) {
                if (isUsable(item)) {
                    item.click();
                    return true;
                }
            }
            const items = menu.querySelectorAll('tp-yt-paper-item, [role="menuitem"], button');
            for (const item of items) {
                if (!isUsable(item)) continue;
                const aria = norm(item.getAttribute && item.getAttribute("aria-label"));
                const text = norm(item.textContent);
                if (UPLOAD_MENU_LABELS.has(aria) || UPLOAD_MENU_LABELS.has(text)) {
                    item.click();
                    return true;
                }
            }
        }
        return false;
    };
