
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
    const midrollDialogLabels = ["mid-roll ad slots", "中贴片广告位", "插播广告时段", "插播广告位", "插播廣告時段", "片中廣告時段"];
    const midrollDialog = () => [...document.querySelectorAll('[role="dialog"], dialog, tp-yt-paper-dialog')]
        .find(el => isVisible(el) && (
            midrollDialogLabels.includes(norm(el.getAttribute("aria-label")))
            || midrollDialogLabels.includes(norm(document.getElementById?.(el.getAttribute("aria-labelledby"))?.textContent))
            || [...el.querySelectorAll('h1, h2, h3, [role="heading"]')]
                .some(heading => midrollDialogLabels.includes(norm(heading.textContent)) && isVisible(heading))
        ));
    const midrollsIneligible = () => {
        const dialog = document.querySelector("ytcp-uploads-dialog");
        if (!isWizardDialogVisible(dialog)) return false;
        return Array.from(dialog.querySelectorAll("*")).some(el => {
            const message = norm(el.textContent);
            return (message === "only videos longer than 8 minutes are eligible for mid-roll ads during video"
                || /^(?=[^。！？.]*8\s*分[钟鐘])(?=[^。！？.]*[广廣]告)(?:只[有能]|僅有|僅限|仅有|仅限)[^。！？.]{1,95}[。.]?$/.test(message)
                && /插播|片中|中插/.test(message) && /超过|超過|以上|至少|達到|达到/.test(message))
                && isVisible(el);
        });
    };
    const findBlockingModal = () => {
        const wizardRoot = document.querySelector("ytcp-uploads-dialog");
        const receipts = Array.from(document.querySelectorAll(
            'ytcp-video-share-dialog, ytcp-uploads-still-processing-dialog, [test-id="video-published-dialog"], [test-id="upload-confirmation-dialog"]'
        )).filter(isWizardDialogVisible);
        const midrollDlg = midrollDialog();
        const candidates = document.querySelectorAll(
            'ytcp-dialog[open], tp-yt-paper-dialog[aria-modal="true"], tp-yt-paper-dialog[opened], [role="dialog"], dialog[open]'
        );
        for (const cand of candidates) {
            if (cand === wizardRoot || cand === midrollDlg) continue;
            if (wizardRoot && wizardRoot.contains && wizardRoot.contains(cand) && cand.id === "dialog") continue;
            if (receipts.some(r => r === cand || (r.contains && r.contains(cand)))) continue;
            if (midrollDlg && midrollDlg.contains && midrollDlg.contains(cand)) continue;
            if (cand.matches && cand.matches('ytcp-text-menu, tp-yt-iron-dropdown, [role="menu"], .ytcp-text-menu')) continue;
            if (cand.closest && cand.closest('ytcp-text-menu, tp-yt-iron-dropdown, [role="menu"]')) continue;
            if (isVisible(cand)) {
                const text = (cand.innerText || cand.textContent || "").trim().slice(0, 300);
                if (text) {
                    return { element: cand, text };
                }
            }
        }
        return null;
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
