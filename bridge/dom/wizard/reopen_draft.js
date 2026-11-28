(expectedVideoId) => {/* studio-wizard-helpers */
    const extractRowVideoId = (row) => {
        if (!row) return null;
        const fromAttr = row.getAttribute && row.getAttribute("data-video-id");
        if (fromAttr) return String(fromAttr).trim();
        if (typeof row.videoId === "string" && row.videoId.trim()) return row.videoId.trim();
        if (row.video && typeof row.video.videoId === "string" && row.video.videoId.trim()) return row.video.videoId.trim();
        const link = row.querySelector ? row.querySelector('a[href*="/video/"], a[href*="youtu.be/"]') : null;
        if (link) {
            const m = (link.getAttribute("href") || "").match(/(?:\/video\/|youtu\.be\/)([A-Za-z0-9_-]{4,32})/);
            if (m) return m[1];
        }
        return null;
    };
    const dlg = document.querySelector("ytcp-uploads-dialog");
    if (dlg && isWizardDialogVisible(dlg)) {
        const dlgPropVid = (typeof dlg.videoId === "string" && dlg.videoId.trim())
            || (dlg.video && typeof dlg.video === "object" && String(dlg.video.videoId || dlg.video.id || "").trim())
            || null;
        if (dlgPropVid === expectedVideoId) {
            return JSON.stringify({ok: true, status: "ready"});
        }
        const link = dlg.querySelector('a#video-link[href*="youtu.be/"], a[href*="youtu.be/"], a[href*="/video/"]');
        const m = link ? (link.getAttribute("href") || "").match(/(?:youtu\.be\/|\/video\/)([A-Za-z0-9_-]{4,32})/) : null;
        if (m && m[1] === expectedVideoId) {
            return JSON.stringify({ok: true, status: "ready"});
        }
    }
    const rows = document.querySelectorAll("ytcp-video-row, [data-video-id]");
    let matchedRow = null;
    for (const row of rows) {
        if (extractRowVideoId(row) === expectedVideoId) {
            matchedRow = row;
            break;
        }
    }
    if (!matchedRow) {
        return JSON.stringify({ok: false, error: `exact draft row for video '${expectedVideoId}' not found in Studio content list`});
    }
    const EDIT_DRAFT_LABELS = new Set(["编辑草稿", "edit draft", "編輯草稿"]);
    const scopedBtns = matchedRow.querySelectorAll(".edit-draft-button button, .edit-draft-button");
    let editBtn = null;
    for (const cand of scopedBtns) {
        if (isUsable(cand) && hasNonZeroRect(cand)) {
            editBtn = cand;
            break;
        }
    }
    if (!editBtn) {
        const allBtns = matchedRow.querySelectorAll("button, ytcp-button");
        for (const cand of allBtns) {
            if (!isUsable(cand) || !hasNonZeroRect(cand)) continue;
            const aria = norm(cand.getAttribute && cand.getAttribute("aria-label"));
            const text = norm(cand.textContent);
            if (EDIT_DRAFT_LABELS.has(aria) || EDIT_DRAFT_LABELS.has(text)) {
                editBtn = cand;
                break;
            }
        }
    }
    if (!editBtn) {
        return JSON.stringify({ok: false, error: `visible Edit draft button not found on row for video '${expectedVideoId}'`});
    }
    editBtn.click();
    return JSON.stringify({ok: true, status: "clicked"});
}
