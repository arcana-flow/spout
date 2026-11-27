() => {/* studio-wizard-helpers */
    if (isFilePickerReady()) {
        return JSON.stringify({ok: true, status: "ready"});
    }
    let trigger = null;
    const headers = document.querySelectorAll("header, ytcp-header");
    for (const hdr of headers) {
        if (!isVisible(hdr)) continue;
        const scoped = hdr.querySelectorAll(".ytcpAppHeaderCreateIcon button, .ytcpAppHeaderCreateIcon");
        for (const cand of scoped) {
            if (isUsable(cand)) {
                trigger = cand;
                break;
            }
        }
        if (trigger) break;
    }
    if (!trigger) {
        const legacy = document.querySelectorAll('#create-icon, ytcp-button#upload-icon, [test-id="upload-icon"]');
        for (const cand of legacy) {
            if (isUsable(cand)) {
                trigger = cand;
                break;
            }
        }
    }
    if (!trigger) {
        const CREATE_LABELS = new Set(["create", "创建", "upload videos", "上传视频"]);
        for (const hdr of headers) {
            if (!isVisible(hdr)) continue;
            const buttons = hdr.querySelectorAll("button, ytcp-button");
            for (const cand of buttons) {
                if (!isUsable(cand)) continue;
                const aria = norm(cand.getAttribute && cand.getAttribute("aria-label"));
                const text = norm(cand.textContent);
                if (CREATE_LABELS.has(aria) || CREATE_LABELS.has(text)) {
                    trigger = cand;
                    break;
                }
            }
            if (trigger) break;
        }
    }
    if (!trigger) {
        return JSON.stringify({ok: false, error: "missing upload trigger in Studio header (Create / #create-icon / #upload-icon)"});
    }
    trigger.click();
    if (isFilePickerReady()) {
        return JSON.stringify({ok: true, status: "ready"});
    }
    if (clickUploadMenuItem()) {
        return JSON.stringify({ok: true, status: isFilePickerReady() ? "ready" : "clicked_menu"});
    }
    return JSON.stringify({ok: true, status: "waiting"});
}
