() => {
    const href = window.location.href || "";
    const bodyText = (document.body && document.body.innerText ? document.body.innerText : "").slice(0, 3000);
    const isSignIn = href.includes("accounts.google.com") || /sign in/i.test(document.title || "");
    const isVerify = /verify it'?s you|confirm your identity|2-step verification/i.test(bodyText);
    let channelId = null;
    const chanMatch = href.match(/\/channel\/(UC[A-Za-z0-9_-]+)/);
    if (chanMatch) channelId = chanMatch[1];
    if (!channelId && window.ytcfg && typeof window.ytcfg.get === "function") {
        channelId = window.ytcfg.get("CHANNEL_ID") || null;
    }

    const rows = [];
    document.querySelectorAll('ytcp-video-row, [data-video-id]').forEach((row) => {
        let vid = row.getAttribute('data-video-id') || null;
        if (!vid && typeof row.videoId === "string" && row.videoId.trim()) {
            vid = row.videoId.trim();
        }
        if (!vid && row.video && typeof row.video.videoId === "string" && row.video.videoId.trim()) {
            vid = row.video.videoId.trim();
        }
        if (!vid) {
            const link = row.querySelector('a[href*="/video/"]');
            if (link) {
                const m = (link.getAttribute('href') || "").match(/\/video\/([A-Za-z0-9_-]{4,32})/);
                if (m) vid = m[1];
            }
        }
        const titleEl = row.querySelector('#video-title, a#video-title, [test-id="video-title"]');
        const visEl = row.querySelector('.visibility-label, [test-id="visibility-label"], #visibility-text, ytcp-video-list-cell-visibility .label-span, .label-span');
        const schedEl = row.querySelector('.schedule-date-label, [test-id="schedule-label"]');
        const hasEditDraftBtn = Boolean(
            row.querySelector('.edit-draft-button, [test-id="edit-draft-button"]')
            || Array.from(row.querySelectorAll('ytcp-button, button')).some((btn) => /^(?:edit draft|编辑草稿|編輯草稿)$/i.test((btn.textContent || "").trim()))
        );
        const rowText = (row.innerText || "").trim();
        rows.push({
            video_id: vid,
            title: titleEl ? (titleEl.textContent || "").trim() : "",
            filename: row.getAttribute('data-filename') || "",
            task_token: row.getAttribute('data-task-token') || "",
            visibility_text: visEl ? (visEl.textContent || "").trim() : "",
            schedule_text: schedEl ? (schedEl.textContent || "").trim() : "",
            has_edit_draft_button: hasEditDraftBtn,
            row_text: rowText.slice(0, 400)
        });
    });

    return JSON.stringify({
        url: href,
        active_channel_id: channelId,
        sign_in_required: isSignIn,
        verification_required: isVerify,
        list_ready: rows.length > 0 || Boolean(document.querySelector(
            'ytcp-video-section ytcp-empty-state, ytcp-video-section [test-id="empty-video-list"]'
        )),
        rows: rows
    });
}
