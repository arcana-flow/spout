(operation, timestamp) => {
/* studio-wizard-helpers */
    const dialog = midrollDialog();
    if (!dialog) {
        return JSON.stringify(operation === "inspect"
            ? {ok: true, open: false, ready: false, slots: []}
            : {ok: false, error: "mid-roll editor dialog is not visible"});
    }
    const labelMatches = (el, labels) =>
        [el.getAttribute("aria-label"), el.getAttribute("label"), el.textContent,
            ...Array.from(el.labels || [], label => label.textContent)]
            .some(label => labels.includes(norm(label)));
    const button = (ids, labels) =>
        [...dialog.querySelectorAll(ids)].find(isUsable)
        || [...dialog.querySelectorAll('button, [role="button"], ytcp-button')]
            .find(el => isUsable(el) && labelMatches(el, labels));
    const fields = [...dialog.querySelectorAll('input, [role="textbox"]')]
        .filter(el => ["", "text", "tel"].includes(el.getAttribute("type") || "")
            && typeof el.value === "string" && isVisible(el));
    const lastField = fields.at(-1);
    const input = (isUsable(lastField) && lastField) || [...dialog.querySelectorAll('#ad-break-timestamp-input, input[aria-label*="timestamp" i], input[placeholder*="0:00"]')]
        .find(isUsable);
    const seconds = value => {
        const stamp = String(value || "").trim();
        if (!/^\d{1,3}(?::\d{2}){1,3}$/.test(stamp)) return null;
        const parts = stamp.split(":").map(Number);
        // Studio can snap a whole-second placement forward by one frame.
        const frame = parts.length >= 3 ? parts.pop() : 0;
        return frame > 1 ? stamp : parts.reduce((total, part) => total * 60 + part, 0);
    };
    const rows = [...dialog.querySelectorAll('.ad-break-row, ytcp-ad-break-row, ytcp-video-ad-break, [data-ad-break-timestamp], [test-id="ad-break-row"]')]
        .filter(isVisible);
    const slots = (rows.length ? rows.filter(row => !/ad slot\s*\(automatic\)|广告位\s*[（(]\s*自动\s*[）)]/i.test(row.innerText || row.textContent)).map(row =>
        row.getAttribute("data-ad-break-timestamp") ||
        row.querySelector('[test-id="ad-break-timestamp"], .ad-break-timestamp, input')?.value ||
        row.querySelector('[test-id="ad-break-timestamp"], .ad-break-timestamp')?.textContent ||
        row.textContent
    ) : fields.slice(0, -1).map(field => field.value)).map(seconds).filter(slot => slot !== null);

    const automatic = [...dialog.querySelectorAll('input[type="checkbox"], [role="checkbox"], ytcp-checkbox-lit')]
        .find(el => isVisible(el) && labelMatches(el, ["automatic ad slots", "自动广告位", "自动广告时段", "自動廣告時段"]))
        || [...dialog.querySelectorAll('#auto-midrolls-checkbox')].find(isVisible);
    const autoEnabled = isCheckedRadio(automatic);
    const add = button('#add-ad-break-button, [test-id="add-ad-break"]', ["insert ad slot", "插入广告位", "插入广告时段", "插入廣告時段"]);
    const save = button('#save-midrolls-button, [test-id="save-midrolls"], #continue-button', ["continue", "继续", "繼續"]);

    if (operation === "inspect") {
        return JSON.stringify({
            ok: true, open: true, ready: Boolean(input && automatic),
            slots, automatic: autoEnabled, addEnabled: Boolean(add), saveEnabled: Boolean(save),
            timecode: seconds(input?.value),
        });
    }
    if (!input) return JSON.stringify({ok: false, error: "mid-roll timeline textbox is not ready"});
    if (operation === "enable_automatic") {
        if (!automatic || (!autoEnabled && !isUsable(automatic))) {
            return JSON.stringify({ok: false, error: "Automatic ad slots checkbox is unavailable"});
        }
        if (!autoEnabled) automatic.click();
    } else if (operation === "enter") {
        input.focus?.();
        input.value = timestamp;
        input.dispatchEvent(new Event("input", {bubbles: true, composed: true}));
        input.dispatchEvent(new Event("change", {bubbles: true}));
    } else if (operation === "add") {
        if (!add || seconds(input.value) !== seconds(timestamp)) {
            return JSON.stringify({ok: false, error: "Studio rejected the mid-roll timecode"});
        }
        add.click();
    } else if (operation === "save") {
        if (!save || !autoEnabled) {
            return JSON.stringify({ok: false, error: "Continue requires enabled Automatic ad slots"});
        }
        save.click();
    } else if (operation === "back") {
        const back = button("#back-button", ["back", "返回", "上一步"]);
        if (!back) return JSON.stringify({ok: false, error: "missing mid-roll editor Back button"});
        back.click();
    } else {
        return JSON.stringify({ok: false, error: "unknown mid-roll editor operation"});
    }
    return JSON.stringify({ok: true});
}
