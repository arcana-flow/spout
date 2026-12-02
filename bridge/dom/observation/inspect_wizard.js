() => {
    const href = window.location.href || "";
    const title = document.title || "";
    const bodyText = (document.body && document.body.innerText ? document.body.innerText : "").slice(0, 3000);
    const isSignIn = href.includes("accounts.google.com") || /sign in/i.test(title) || Boolean(document.querySelector('input[type="email"][name="identifier"]'));
    const isVerify = /verify it'?s you|confirm your identity|2-step verification|additional verification/i.test(bodyText);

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
    if (!channelId) {
        const chLink = document.querySelector('a[href*="/channel/UC"]');
        if (chLink) {
            const lm = (chLink.getAttribute('href') || "").match(/\/channel\/(UC[A-Za-z0-9_-]+)/);
            if (lm) channelId = lm[1];
        }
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

    const isCheckedRadio = (el) => Boolean(
        el && (el.hasAttribute("checked") || el.getAttribute("aria-checked") === "true" || el.checked === true)
    );

    const extractVideoId = (root, allowThumbImg = false) => {
        if (!root) return null;
        if (typeof root.videoId === "string" && /^[A-Za-z0-9_-]{4,32}$/.test(root.videoId.trim())) {
            return root.videoId.trim();
        }
        if (root.video && typeof root.video === "object") {
            const rv = root.video.videoId || root.video.id;
            if (typeof rv === "string" && /^[A-Za-z0-9_-]{4,32}$/.test(rv.trim())) {
                return rv.trim();
            }
        }
        const primaryLink = root.querySelector('a#video-link[href*="youtu.be/"], a#video-link[href*="youtube.com/watch?v="]');
        const link = primaryLink || root.querySelector('a[href*="youtu.be/"], a[href*="youtube.com/watch?v="], a[href*="/video/"]');
        if (link) {
            const lh = link.getAttribute("href") || "";
            const m = lh.match(/(?:youtu\.be\/|v=|\/video\/)([A-Za-z0-9_-]{4,32})/);
            if (m) return m[1];
        }
        const shareInput = root.querySelector('input[value*="youtu.be/"], input[value*="youtube.com/watch?v="]');
        if (shareInput) {
            const m = (shareInput.value || "").match(/(?:youtu\.be\/|v=)([A-Za-z0-9_-]{4,32})/);
            if (m) return m[1];
        }
        if (allowThumbImg) {
            const thumb = root.querySelector('img[src*="/vi/"]');
            if (thumb) {
                const tm = (thumb.getAttribute("src") || "").match(/\/vi\/([A-Za-z0-9_-]{4,32})\//);
                if (tm) return tm[1];
            }
        }
        return null;
    };

    // Scope draftVideoId strictly to the active visible upload wizard container or a /video/<id> URL.
    // Ignore stale closed ytcp-uploads-dialog instances whose inner tp-yt-paper-dialog is hidden.
    let draftVideoId = null;
    const urlVidMatch = href.match(/\/video\/([A-Za-z0-9_-]{4,32})/);
    if (urlVidMatch) draftVideoId = urlVidMatch[1];
    const wizardRoot = document.querySelector(
        'ytcp-uploads-dialog, [test-id="uploads-dialog"], ytcp-uploads-video-link, .video-url-fadeable'
    );
    const wizardVisible = Boolean(wizardRoot && isWizardDialogVisible(wizardRoot));
    if (!draftVideoId && wizardVisible) {
        draftVideoId = extractVideoId(wizardRoot, false);
    }

    // Scope receipt detection strictly to a VISIBLE post-submit confirmation dialog with
    // platform-specific positive save/publish/schedule confirmation AND a video ID inside that dialog.
    // Handles both ytcp-video-share-dialog and ytcp-uploads-still-processing-dialog (real Chrome 158
    // private/processing save receipt, which exposes videoId + video.draftStatus="DRAFT_STATUS_NONE"
    // without an anchor link). Generic uploading/draft text must never confirm an unsubmitted draft.
    const receiptCandidates = document.querySelectorAll(
        'ytcp-video-share-dialog, ytcp-uploads-still-processing-dialog, [test-id="video-published-dialog"], [test-id="upload-confirmation-dialog"]'
    );
    let receiptDialog = null;
    for (const candidate of receiptCandidates) {
        if (isWizardDialogVisible(candidate)) {
            receiptDialog = candidate;
            break;
        }
    }
    let receiptConfirmed = false;
    let confirmedVideoId = null;
    if (receiptDialog) {
        const dText = receiptDialog.innerText || "";
        const spVideo = receiptDialog.video && typeof receiptDialog.video === "object" ? receiptDialog.video : null;
        const spDraftStatus = spVideo && typeof spVideo.draftStatus === "string" ? spVideo.draftStatus : null;
        const explicitNonDraft = spDraftStatus === "DRAFT_STATUS_NONE";
        const explicitStillDraft = Boolean(spDraftStatus && spDraftStatus !== "DRAFT_STATUS_NONE");
        if (spVideo && typeof spVideo.channelId === "string" && /^UC[A-Za-z0-9_-]{1,62}$/.test(spVideo.channelId)) {
            channelId = spVideo.channelId;
        }
        const isStillProcessingDialog = receiptDialog.tagName === "YTCP-UPLOADS-STILL-PROCESSING-DIALOG";
        const hasPositiveReceipt = /video published|video saved|video scheduled|your video will be published|your video is set to (?:private|unlisted|public)|视频已发布|视频已保存|视频已设为定时发布|视频将于.+(?:发布|设为公开)|你的视频已设为(?:私享|不公开列出|公开)|影片已發布|影片已儲存|你的影片已設為(?:私人|不公開|公開)/i.test(dText)
            || (isStillProcessingDialog && /video processing|still processing.*(?:private|unlisted|public) video|正在处理视频|系统仍在处理你(?:私享|不公开列出|公开)视频|正在處理影片|系統仍在處理你(?:私人|不公開|公開)影片/i.test(dText));
        const isDraftOnly = explicitStillDraft
            || (/\bdraft\b|草稿/i.test(dText) && !explicitNonDraft && !/video published|video scheduled|视频已发布|视频已设为定时发布|影片已發布/i.test(dText));
        const dialogVid = extractVideoId(receiptDialog, true);
        if ((hasPositiveReceipt || explicitNonDraft) && !isDraftOnly && dialogVid) {
            receiptConfirmed = true;
            confirmedVideoId = dialogVid;
        }
    }

    // Detect active Studio wizard step from stepper badges / active step panels (English + zh-Hans/zh-Hant).
    const normalizeStep = (raw) => {
        const s = (raw || "").toLowerCase();
        if (s.includes("detail") || s.includes("详细") || s.includes("详情") || s.includes("詳細")) return "details";
        if (s.includes("monetiz") || s.includes("获利") || s.includes("创收") || s.includes("營利")) return "monetization";
        if (s.includes("suitab") || s.includes("rating") || s.includes("广告适宜性") || s.includes("廣告適宜性")) return "ad_suitability";
        if (s.includes("element") || s.includes("视频元素") || s.includes("影片元素")) return "elements";
        if (s.includes("check") || s.includes("检查") || s.includes("檢查")) return "checks";
        if (s.includes("visib") || s.includes("review") || s.includes("公开范围") || s.includes("浏览权限") || s.includes("公開範圍")) return "visibility";
        if (s.includes("upload") || s.includes("上传") || s.includes("上傳")) return "upload";
        return null;
    };
    let wizardStep = null;
    const activeBadge = document.querySelector(
        'ytcp-stepper [active], ytcp-stepper [state="active"], [step-id][active], [step-id][selected], [aria-current="step"], .step-badge[active]'
    );
    if (activeBadge && isVisible(activeBadge)) {
        wizardStep = normalizeStep(
            activeBadge.getAttribute("step-id")
            || activeBadge.getAttribute("test-id")
            || activeBadge.getAttribute("id")
            || activeBadge.textContent
        );
    }
    if (wizardVisible && [...wizardRoot.querySelectorAll('h1, h2, h3, [role="heading"]')].some(
        el => isVisible(el) && normalizeStep(el.textContent) === "ad_suitability"
    )) {
        wizardStep = "ad_suitability";
    }
    if (!wizardStep && wizardVisible && wizardRoot.querySelector('ytcp-uploads-file-picker, input[type="file"][name="Filedata"]')) {
        wizardStep = "upload";
    }

    // Detect Studio transfer percentage conservatively:
    // - Ignore hidden progressbars and top-of-dialog loading bars (value="0" outside ytcp-video-upload-progress).
    // - Ignore media slider progressbars (tp-yt-paper-slider / #sliderBar volume=100%).
    // - Read localized upload progress and #uploading-tooltip ("视频上传完毕") without confusing checks %.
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
    if (uploadPercent === null) {
        const progressEl = document.querySelector("ytcp-video-upload-progress");
        const tooltipEl = document.querySelector("ytcp-video-upload-progress #uploading-tooltip, #uploading-tooltip");
        const progressText = [
            progressEl ? (progressEl.innerText || progressEl.textContent || "") : "",
            tooltipEl ? (tooltipEl.textContent || "") : "",
            wizardVisible ? (wizardRoot.innerText || "") : "",
            bodyText
        ].join(" ");
        const pctMatch = progressText.match(/(\d{1,3})%\s*(?:uploaded|uploading|已上传|上传中|已上傳|上傳中)/i)
            || progressText.match(/(?:已上传|正在上传|已上傳|正在上傳)\s*[:：]?\s*(\d{1,3})%/i);
        if (pctMatch) {
            uploadPercent = Math.max(0, Math.min(100, parseInt(pctMatch[1], 10)));
        } else if (receiptConfirmed || /upload complete|checks complete|finished processing|视频上传完毕|上传完毕|上传完成|检查完毕|处理完毕|影片上傳完畢|上傳完畢|上傳完成/i.test(progressText)) {
            uploadPercent = 100;
        }
    }

    const stepScope = wizardVisible ? wizardRoot : document;
    const hasVisibleMatch = (root, sel) => {
        for (const el of root.querySelectorAll(sel)) {
            if (isVisible(el)) return true;
        }
        return false;
    };
    const monetizationEnabled = hasVisibleMatch(
        stepScope,
        '[test-id="MONETIZATION"], #step-badge-MONETIZATION, ytcp-video-monetization-edit-dialog, ytcp-video-monetization'
    );
    const adSuitabilityRequired = wizardStep === "ad_suitability" || hasVisibleMatch(
        stepScope,
        '[test-id="CONTENT_RATINGS"], #step-badge-CONTENT_RATINGS, ytcp-uploads-content-ratings'
    );

    // Detect COPPA / Made for Kids audience classification state (without guessing).
    const audienceRoot = wizardVisible ? wizardRoot : document;
    const mfkRadio = audienceRoot.querySelector('tp-yt-paper-radio-button[name="VIDEO_MADE_FOR_KIDS_MFK"]');
    const notMfkRadio = audienceRoot.querySelector('tp-yt-paper-radio-button[name="VIDEO_MADE_FOR_KIDS_NOT_MFK"]');
    const audienceRequired = Boolean((mfkRadio && isVisible(mfkRadio)) || (notMfkRadio && isVisible(notMfkRadio)));
    let displayedAudience = null;
    if (mfkRadio && isCheckedRadio(mfkRadio)) displayedAudience = "made_for_kids";
    else if (notMfkRadio && isCheckedRadio(notMfkRadio)) displayedAudience = "not_made_for_kids";

    // Detect selected visibility radio button (only when visible, never from stale closed dialog).
    let displayedVisibility = null;
    for (const [name, out] of [["PRIVATE", "private"], ["UNLISTED", "unlisted"], ["PUBLIC", "public"]]) {
        const radio = stepScope.querySelector(`tp-yt-paper-radio-button[name="${name}"]`);
        if (radio && isVisible(radio) && isCheckedRadio(radio)) {
            displayedVisibility = out;
            break;
        }
    }

    if (receiptDialog) {
        const actual = receiptDialog.video?.visibility?.userSetVisibility;
        const text = (receiptDialog.innerText || "").toLowerCase();
        displayedVisibility = null;
        if (/PRIVATE$/.test(actual || "")) displayedVisibility = "private";
        else if (/UNLISTED$/.test(actual || "")) displayedVisibility = "unlisted";
        else if (/PUBLIC$/.test(actual || "")) displayedVisibility = "public";
        else if (/(?:set to|processing).*\bprivate\b|(?:已设为|处理你)私享|(?:已設為|處理你)私人/.test(text)) displayedVisibility = "private";
        else if (/(?:set to|processing).*\bunlisted\b|(?:已设为|处理你)不公开列出|(?:已設為|處理你)不公開/.test(text)) displayedVisibility = "unlisted";
        else if (/video published|set to public|视频已发布|影片已發布/.test(text)) displayedVisibility = "public";
    }

    // Read Studio's real displayed schedule date, time, and timezone controls.
    // When a post-submit receipt dialog is visible, read schedule evidence ONLY from inside
    // that dialog (not stale background controls); if the receipt dialog omits date fields,
    // return nulls so the Rust orchestrator preserves the pre-submit verified instant.
    const firstVisible = (root, sel) => {
        for (const el of root.querySelectorAll(sel)) {
            if (isVisible(el)) return el;
        }
        return null;
    };
    let scheduleDate = null;
    let scheduleTime = null;
    let scheduleTz = null;
    if (receiptDialog) {
        const dEl = receiptDialog.querySelector('[test-id="schedule-date"]');
        const tEl = receiptDialog.querySelector('[test-id="schedule-time"]');
        const zEl = receiptDialog.querySelector('[test-id="schedule-timezone"]');
        scheduleDate = dEl ? (dEl.value || dEl.textContent || "").trim() || null : null;
        scheduleTime = tEl ? (tEl.value || tEl.textContent || "").trim() || null : null;
        scheduleTz = zEl ? (zEl.value || zEl.getAttribute("data-timezone-offset") || zEl.textContent || "").trim() || null : null;
    } else {
        const scheduleRadio = firstVisible(stepScope, '#schedule-radio-button, tp-yt-paper-radio-button[name="SCHEDULE"]');
        const scheduleSelected = Boolean(scheduleRadio && isCheckedRadio(scheduleRadio))
            || Boolean(firstVisible(stepScope, '#publish-from-private-non-sponsor-selector'));
        const dateInput = firstVisible(stepScope, '#datepicker-trigger input, ytcp-date-picker input, input[aria-label*="date" i], input[aria-label*="日期"]');
        const timeInput = firstVisible(stepScope, '#time-of-day-trigger input, #time-of-day-container input, input[aria-label*="time" i], input[aria-label*="时间"], input[aria-label*="時間"]');
        const tzEl = firstVisible(stepScope, '#timezone-select-button, ytcp-timezone-select, select[aria-label*="time zone" i], select[aria-label*="时区"], select[aria-label*="時區"], .timezone-label, [aria-label*="time zone" i], [aria-label*="时区"]');
        const dateDisplay = dateInput || firstVisible(stepScope, '#datepicker-trigger [role="button"]');
        scheduleDate = scheduleSelected && dateDisplay ? (dateDisplay.value || dateDisplay.textContent || "").trim() || null : null;
        scheduleTime = scheduleSelected && timeInput ? (timeInput.value || timeInput.textContent || "").trim() || null : null;
        const localTimezone = firstVisible(stepScope, 'ytcp-datetime-picker yt-icon[aria-label*="GMT"], ytcp-datetime-picker yt-icon[aria-label*="格林尼治"]');
        scheduleTz = scheduleSelected && tzEl ? (tzEl.value || tzEl.getAttribute("data-timezone-offset") || localTimezone?.getAttribute("aria-label") || tzEl.textContent || "").trim() || null : null;
    }

    // Detect predefined multi-branch options when multiple selectable branches are present.
    const availableBranches = [];
    const seenBranches = new Set();
    const addBranch = (id, label) => {
        if (!id || seenBranches.has(id)) return;
        seenBranches.add(id);
        availableBranches.push({ id, label: (label || id).trim().slice(0, 120) });
    };
    stepScope.querySelectorAll('[data-branch-id]').forEach((el) => {
        if (isVisible(el)) {
            addBranch(el.getAttribute('data-branch-id'), el.getAttribute('aria-label') || el.textContent);
        }
    });
    if (availableBranches.length === 0 && wizardStep === "monetization") {
        const autoEl = firstVisible(stepScope, '#auto-midrolls-radio, [name="AUTO_MIDROLLS"], [test-id="auto-midrolls"]');
        const manualEl = firstVisible(stepScope, '#manual-midrolls-radio, [name="MANUAL_MIDROLLS"], #manage-midrolls-button, [test-id="manage-midrolls"]');
        if (autoEl && manualEl) {
            addBranch("auto_midrolls", autoEl.textContent || "Automatic mid-roll placements");
            addBranch("manual_midroll_editor", manualEl.textContent || "Manual mid-roll timestamp editor");
        }
    }

    let dialogText = null;
    const midrollLabels = ["mid-roll ad slots", "中贴片广告位", "插播广告时段", "插播广告位", "插播廣告時段", "片中廣告時段"];
    const normDlg = (s) => (s || "").replace(/\s+/g, " ").trim().toLowerCase();
    const midrollDlg = [...document.querySelectorAll('[role="dialog"], dialog, tp-yt-paper-dialog')].find(el => {
        if (!isVisible(el)) return false;
        const ariaLabel = normDlg(el.getAttribute && el.getAttribute("aria-label"));
        const labelledById = el.getAttribute && el.getAttribute("aria-labelledby");
        const labelledByText = labelledById ? normDlg(document.getElementById && document.getElementById(labelledById)?.textContent) : "";
        if (midrollLabels.includes(ariaLabel) || midrollLabels.includes(labelledByText)) return true;
        return [...el.querySelectorAll('h1, h2, h3, [role="heading"]')].some(
            h => midrollLabels.includes(normDlg(h.textContent)) && isVisible(h)
        );
    });
    for (const dlg of document.querySelectorAll(
        'ytcp-dialog[open], tp-yt-paper-dialog[aria-modal="true"], tp-yt-paper-dialog[opened], [role="dialog"], dialog[open]'
    )) {
        if (dlg === receiptDialog || dlg === wizardRoot || dlg === midrollDlg) continue;
        if (wizardStep === "monetization" && dlg.closest?.('ytcp-video-monetization-edit-dialog')) continue;
        if (scheduleDate && dlg.querySelector('ytcp-scrollable-calendar#calendar')) continue;
        if (receiptDialog && receiptDialog.contains && receiptDialog.contains(dlg)) continue;
        if (wizardRoot && wizardRoot.contains && wizardRoot.contains(dlg) && dlg.id === "dialog") continue;
        if (midrollDlg && midrollDlg.contains && midrollDlg.contains(dlg)) continue;
        if (dlg.matches && dlg.matches('ytcp-text-menu, tp-yt-iron-dropdown, [role="menu"], .ytcp-text-menu')) continue;
        if (dlg.closest && dlg.closest('ytcp-text-menu, tp-yt-iron-dropdown, [role="menu"]')) continue;
        if (isVisible(dlg)) {
            const txt = (dlg.innerText || dlg.textContent || "").trim().slice(0, 300);
            if (txt) {
                dialogText = txt;
                break;
            }
        }
    }

    return JSON.stringify({
        url: href,
        active_channel_id: channelId,
        sign_in_required: isSignIn,
        verification_required: isVerify,
        verification_detail: isVerify ? "Google account verification challenge detected" : null,
        wizard_step: wizardStep,
        upload_percent: uploadPercent,
        monetization_enabled: monetizationEnabled,
        ad_suitability_required: adSuitabilityRequired,
        draft_video_id: draftVideoId,
        confirmed_video_id: confirmedVideoId,
        receipt_confirmed: receiptConfirmed,
        displayed_visibility: displayedVisibility,
        audience_required: audienceRequired,
        displayed_audience: displayedAudience,
        schedule_date: scheduleDate,
        schedule_time: scheduleTime,
        schedule_tz: scheduleTz,
        available_branches: availableBranches,
        dialog_message: dialogText || null,
        page_summary: bodyText.slice(0, 500)
    });
}
