(scheduled) => {
/* studio-wizard-helpers */
    const modal = findBlockingModal();
    if (!modal) {
        return JSON.stringify({ok: true, clicked: false});
    }
    const STILL_CHECKING_RE = /still checking your content|checks have been completed|publish anyway|仍在检查|仍在檢查|检查尚未完成|檢查尚未完成|仍然发布|仍要发布|仍然發布|仍要發布/i;
    if (!STILL_CHECKING_RE.test(modal.text || "")) {
        return JSON.stringify({ok: true, clicked: false});
    }
    const CONFIRM_LABELS = new Set([
        "publish anyway",
        "save anyway",
        "仍然发布",
        "仍要发布",
        "仍然發布",
        "仍要發布",
        "仍然保存",
        "仍要保存",
        "仍然儲存",
        "仍要儲存",
    ]);
    const dlg = modal.element;
    const scheduledNotice = (/still checking your content/i.test(modal.text)
        && /come back before your video is published/i.test(dlg.innerText))
        || (/我们仍在检查你的内容/.test(modal.text) && /请在你的视频于.+发布之前保持关注/.test(dlg.innerText));
    if (scheduled && scheduledNotice) {
        const acknowledge = dlg.querySelector('#primary-action-button');
        if (isUsable(acknowledge) && /^(?:got it|知道了)$/.test(norm(acknowledge.innerText || acknowledge.textContent))) {
            acknowledge.click();
            return JSON.stringify({ok: true, clicked: true});
        }
    }
    const directBtn = dlg.querySelector('#publish-anyway-button, [test-id="publish-anyway-button"]');
    if (directBtn && isVisible(directBtn) && !isDisabled(directBtn)) {
        directBtn.click();
        return JSON.stringify({ok: true, clicked: true});
    }
    for (const cand of dlg.querySelectorAll('button, ytcp-button, tp-yt-paper-button, [role="button"]')) {
        if (!isVisible(cand) || isDisabled(cand)) continue;
        const aria = norm(cand.getAttribute && cand.getAttribute("aria-label"));
        const labelAttr = norm(cand.getAttribute && cand.getAttribute("label"));
        const text = norm(cand.textContent);
        if (CONFIRM_LABELS.has(aria) || CONFIRM_LABELS.has(labelAttr) || CONFIRM_LABELS.has(text)) {
            cand.click();
            return JSON.stringify({ok: true, clicked: true});
        }
    }
    return JSON.stringify({ok: true, clicked: false});
}
