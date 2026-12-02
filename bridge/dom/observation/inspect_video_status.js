(expectedVideoId) => {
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
    if (!channelId) {
        const chAttr = document.querySelector('[data-channel-id]');
        if (chAttr) channelId = chAttr.getAttribute('data-channel-id') || null;
    }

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

    const openWizard = document.querySelector("ytcp-uploads-dialog");
    let openShareDialog = null;
    for (const cand of document.querySelectorAll(
        'ytcp-video-share-dialog, ytcp-uploads-still-processing-dialog, [test-id="video-published-dialog"], [test-id="upload-confirmation-dialog"]'
    )) {
        if (isWizardDialogVisible(cand)) {
            openShareDialog = cand;
            break;
        }
    }
    const inOpenDraftWizard = Boolean(openWizard && isWizardDialogVisible(openWizard) && !openShareDialog);

    let videoId = null;
    const vidMatch = href.match(/\/video\/([A-Za-z0-9_-]{4,32})/);
    if (vidMatch) videoId = vidMatch[1];
    if (!videoId && openShareDialog) {
        if (typeof openShareDialog.videoId === "string" && /^[A-Za-z0-9_-]{4,32}$/.test(openShareDialog.videoId.trim())) {
            videoId = openShareDialog.videoId.trim();
        } else if (openShareDialog.video && typeof openShareDialog.video === "object") {
            const rv = openShareDialog.video.videoId || openShareDialog.video.id;
            if (typeof rv === "string" && /^[A-Za-z0-9_-]{4,32}$/.test(rv.trim())) videoId = rv.trim();
        }
        if (!videoId) {
            const slink = openShareDialog.querySelector('a[href*="youtu.be/"], a[href*="youtube.com/watch?v="], a[href*="/video/"]');
            if (slink) {
                const sm = (slink.getAttribute("href") || "").match(/(?:youtu\.be\/|v=|\/video\/)([A-Za-z0-9_-]{4,32})/);
                if (sm) videoId = sm[1];
            }
        }
        if (!videoId) {
            const simg = openShareDialog.querySelector('img[src*="/vi/"]');
            if (simg) {
                const tm = (simg.getAttribute("src") || "").match(/\/vi\/([A-Za-z0-9_-]{4,32})\//);
                if (tm) videoId = tm[1];
            }
        }
        if (openShareDialog.video && typeof openShareDialog.video.channelId === "string" && /^UC[A-Za-z0-9_-]{1,62}$/.test(openShareDialog.video.channelId)) {
            channelId = openShareDialog.video.channelId;
        }
    }
    if (!videoId) {
        const searchRoot = inOpenDraftWizard ? openWizard : openShareDialog;
        const link = searchRoot?.querySelector('a#video-link[href*="youtu.be/"], a#video-link[href*="youtube.com/watch?v="], a[href*="youtu.be/"], a[href*="youtube.com/watch?v="]');
        if (link && (inOpenDraftWizard || isVisible(link))) {
            const m = (link.getAttribute("href") || "").match(/(?:youtu\.be\/|v=)([A-Za-z0-9_-]{4,32})/);
            if (m) videoId = m[1];
        }
    }

    // If on the channel content list (no open upload dialog) and an expected video ID was supplied,
    // verify strictly against the exact matching YTCP-VIDEO-ROW (via row.video.videoId / row.videoId / attr).
    const expectedVid = typeof expectedVideoId === "string" ? expectedVideoId.trim() : "";
    let matchedRow = null;
    if (!videoId && expectedVid && !inOpenDraftWizard) {
        const rows = document.querySelectorAll('ytcp-video-row, [data-video-id]');
        for (const row of rows) {
            let rv = row.getAttribute('data-video-id') || null;
            if (!rv && typeof row.videoId === "string" && row.videoId.trim()) rv = row.videoId.trim();
            if (!rv && row.video && typeof row.video.videoId === "string" && row.video.videoId.trim()) rv = row.video.videoId.trim();
            if (!rv) {
                const rlink = row.querySelector('a[href*="/video/"]');
                if (rlink) {
                    const rm = (rlink.getAttribute('href') || "").match(/\/video\/([A-Za-z0-9_-]{4,32})/);
                    if (rm) rv = rm[1];
                }
            }
            if (rv === expectedVid) {
                matchedRow = row;
                videoId = rv;
                break;
            }
        }
    }

    if (matchedRow) {
        const rVisEl = matchedRow.querySelector('.visibility-label, [test-id="visibility-label"], #visibility-text, ytcp-video-list-cell-visibility .label-span, .label-span');
        const rVisText = (rVisEl ? (rVisEl.textContent || "") : "").toLowerCase();
        const rEditBtn = matchedRow.querySelector('.edit-draft-button, [test-id="edit-draft-button"]');
        const hasEditDraftBtn = Boolean(
            (rEditBtn && isVisible(rEditBtn))
            || Array.from(matchedRow.querySelectorAll('ytcp-button, button')).some((btn) => isVisible(btn) && /^(?:edit draft|编辑草稿|編輯草稿)$/i.test((btn.textContent || "").trim()))
        );
        const isDraftRow = hasEditDraftBtn || /\bdraft\b|edit draft|草稿|编辑草稿|編輯草稿/i.test(rVisText);
        let rVis = null;
        if (rVisText.includes("private") || rVisText.includes("私享") || rVisText.includes("私人")) rVis = "private";
        else if (rVisText.includes("unlisted") || rVisText.includes("不公开") || rVisText.includes("不公開")) rVis = "unlisted";
        else if (rVisText.includes("public") || rVisText.includes("公开") || rVisText.includes("公開")) rVis = "public";
        let rPub = null;
        if (isDraftRow) rPub = "draft";
        else if (/scheduled|已定时|定时发布|已排程/i.test(rVisText)) rPub = "scheduled";
        else if (rVis === "public") rPub = "published";
        else if (rVis) rPub = "saved";
        const rSchedEl = matchedRow.querySelector('.schedule-date-label, [test-id="schedule-label"]');
        return JSON.stringify({
            url: href,
            active_channel_id: channelId,
            sign_in_required: isSignIn,
            verification_required: isVerify,
            video_id: videoId,
            upload_percent: rPub && rPub !== "draft" ? 100 : null,
            processing_state: null,
            publish_state: rPub,
            visibility: rVis,
            schedule_date: rSchedEl ? (rSchedEl.textContent || "").trim() || null : null,
            schedule_time: null,
            schedule_tz: null,
            checks_state: null
        });
    }

    let uploadPercent = null;
    const progressCandidates = document.querySelectorAll(
        'ytcp-video-upload-progress [aria-valuenow], tp-yt-paper-progress[value], [role="progressbar"][aria-valuenow]'
    );
    for (const el of progressCandidates) {
        if (!isVisible(el)) continue;
        if (el.id === "sliderBar" || (el.closest && el.closest("tp-yt-paper-slider"))) continue;
        const val = parseInt(el.getAttribute("aria-valuenow") || el.getAttribute("value") || "", 10);
        if (Number.isNaN(val)) continue;
        const inUploadProgress = Boolean(el.closest && el.closest("ytcp-video-upload-progress"));
        if (!inUploadProgress && el.tagName === "TP-YT-PAPER-PROGRESS" && val === 0) {
            continue;
        }
        uploadPercent = Math.max(0, Math.min(100, val));
        break;
    }
    const shareText = openShareDialog ? (openShareDialog.innerText || openShareDialog.textContent || "") : "";
    const shareVideo = openShareDialog && openShareDialog.video && typeof openShareDialog.video === "object" ? openShareDialog.video : null;
    const shareNonDraft = Boolean(shareVideo && shareVideo.draftStatus === "DRAFT_STATUS_NONE");
    const shareStillDraft = Boolean(shareVideo && typeof shareVideo.draftStatus === "string" && shareVideo.draftStatus !== "DRAFT_STATUS_NONE");

    const progressWidget = document.querySelector("ytcp-video-upload-progress");
    const tooltipWidget = document.querySelector("ytcp-video-upload-progress #uploading-tooltip, #uploading-tooltip");
    const progressText = [
        progressWidget ? (progressWidget.innerText || progressWidget.textContent || "") : "",
        tooltipWidget ? (tooltipWidget.textContent || "") : "",
        shareText,
        bodyText
    ].join(" ");
    if (uploadPercent === null) {
        const pctMatch = progressText.match(/(\d{1,3})%\s*(?:uploaded|uploading|已上传|上传中|已上傳|上傳中)/i)
            || progressText.match(/(?:已上传|正在上传|已上傳|正在上傳)\s*[:：]?\s*(\d{1,3})%/i);
        if (pctMatch) uploadPercent = Math.max(0, Math.min(100, parseInt(pctMatch[1], 10)));
        else if (shareNonDraft || openShareDialog || /upload complete|finished processing|checks complete|视频上传完毕|上传完毕|上传完成|检查完毕|处理完毕|影片上傳完畢|上傳完畢/i.test(progressText)) uploadPercent = 100;
    }

    const procEl = document.querySelector('[test-id="processing-status"], .processing-status, ytcp-video-upload-progress .progress-label');
    let processingState = procEl ? (procEl.textContent || "").trim() : null;
    if (!processingState) {
        const m = progressText.match(/(processing (?:hd|sd|4k)|finished processing|checks complete|upload complete|视频上传完毕|上传完毕|处理完毕|正在处理)/i);
        if (m) processingState = m[1].trim();
    }

    const checksEl = document.querySelector('[test-id="checks-status"], .checks-status');
    let checksState = checksEl ? (checksEl.textContent || "").trim() : null;
    if (!checksState) {
        const m = progressText.match(/(no issues found|checks complete|checking|未发现问题|沒有發現問題|检查完毕|正在检查(?:[：:]\s*\d{1,3}%)?)/i);
        if (m) checksState = m[1].trim();
    }

    let visibility = null;
    if (shareVideo && shareVideo.visibility && typeof shareVideo.visibility.userSetVisibility === "string") {
        const uv = shareVideo.visibility.userSetVisibility.toUpperCase();
        if (uv.includes("PRIVATE")) visibility = "private";
        else if (uv.includes("UNLISTED")) visibility = "unlisted";
        else if (uv.includes("PUBLIC")) visibility = "public";
    }
    const visBadge = document.querySelector('[test-id="visibility-status"], #visibility-text, .visibility-label');
    const visText = visBadge ? (visBadge.textContent || "").toLowerCase() : "";
    if (!visibility) {
        const combinedVis = (visText + " " + shareText).toLowerCase();
        if (combinedVis.includes("private") || combinedVis.includes("私享") || combinedVis.includes("私人")) visibility = "private";
        else if (combinedVis.includes("unlisted") || combinedVis.includes("不公开") || combinedVis.includes("不公開")) visibility = "unlisted";
        else if (combinedVis.includes("public") || combinedVis.includes("公开") || combinedVis.includes("公開")) visibility = "public";
    }
    if (!visibility) {
        for (const [name, out] of [["PRIVATE", "private"], ["UNLISTED", "unlisted"], ["PUBLIC", "public"]]) {
            const radio = document.querySelector(`tp-yt-paper-radio-button[name="${name}"]`);
            if (radio && isVisible(radio) && (radio.hasAttribute("checked") || radio.getAttribute("aria-checked") === "true" || radio.checked === true)) {
                visibility = out;
                break;
            }
        }
    }

    const firstVisibleLive = (sel) => {
        for (const el of document.querySelectorAll(sel)) {
            if (isVisible(el)) return el;
        }
        return null;
    };
    const dateInput = firstVisibleLive('#datepicker-trigger input, ytcp-date-picker input, [test-id="schedule-date"], input[aria-label*="date" i], input[aria-label*="日期"]');
    const timeInput = firstVisibleLive('#time-of-day-trigger input, [test-id="schedule-time"], input[aria-label*="time" i], input[aria-label*="时间"], input[aria-label*="時間"]');
    const tzEl = firstVisibleLive('#timezone-select-button, ytcp-timezone-select, .timezone-label, [test-id="schedule-timezone"], select[aria-label*="time zone" i], select[aria-label*="时区"]');
    const localizedSchedule = shareText.match(/视频将于\s*(\d{4}年\s*\d{1,2}月\s*\d{1,2}日)\s+(\d{1,2}:\d{2})\s*设为公开/);
    const scheduleDate = localizedSchedule?.[1] || (dateInput ? (dateInput.value || dateInput.textContent || "").trim() : null);
    const scheduleTime = localizedSchedule?.[2] || (timeInput ? (timeInput.value || timeInput.textContent || "").trim() : null);
    const localTimezone = firstVisibleLive('ytcp-datetime-picker yt-icon[aria-label*="格林尼治"]');
    const scheduleTz = tzEl ? (tzEl.value || tzEl.getAttribute("data-timezone-offset")
        || (localizedSchedule && localTimezone?.getAttribute("aria-label")) || tzEl.textContent || "").trim() : null;

    let publishState = null;
    const pubBadge = document.querySelector('[test-id="publish-status"], .publish-status');
    if (shareStillDraft || (inOpenDraftWizard && !openShareDialog)) {
        publishState = "draft";
    } else if (openShareDialog && (shareNonDraft || /video processing|still processing.*(?:private|unlisted|public) video|正在处理视频|系统仍在处理你(?:私享|不公开列出|公开)视频|video saved|video published|video scheduled|your video will be published|视频将于.+(?:发布|设为公开)|视频已保存|视频已发布|视频已设为定时发布/i.test(shareText))) {
        if (/your video will be published|视频将于.+(?:发布|设为公开)|video scheduled|\bscheduled\b|已设为定时发布|定时发布|已排程/i.test(shareText)) publishState = "scheduled";
        else if (visibility === "public" || /video published|视频已发布|影片已發布/i.test(shareText)) publishState = "published";
        else publishState = "saved";
    } else if (pubBadge && (pubBadge.textContent || "").trim()) {
        publishState = (pubBadge.textContent || "").trim().toLowerCase();
    }
    return JSON.stringify({
        url: href,
        active_channel_id: channelId,
        sign_in_required: isSignIn,
        verification_required: isVerify,
        video_id: videoId,
        upload_percent: uploadPercent,
        processing_state: processingState || null,
        publish_state: publishState || null,
        visibility: visibility,
        schedule_date: scheduleDate || null,
        schedule_time: scheduleTime || null,
        schedule_tz: scheduleTz || null,
        checks_state: checksState || null
    });
}
