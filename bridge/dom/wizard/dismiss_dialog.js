() => {
/* studio-wizard-helpers */
    const receipts = Array.from(document.querySelectorAll(
        'ytcp-video-share-dialog, ytcp-uploads-still-processing-dialog, [test-id="video-published-dialog"], [test-id="upload-confirmation-dialog"]'
    )).filter(isWizardDialogVisible);
    const modal = findBlockingModal();
    const dlg = modal ? modal.element : null;
    if (!dlg) return JSON.stringify({ok: false, error: 'no open modal dialog to dismiss'});
    const closeBtn = dlg.querySelector('#close-button, [aria-label="Close"], [aria-label="关闭"], [aria-label="關閉"], ytcp-button[label="Dismiss"]');
    if (closeBtn && isVisible(closeBtn) && !isDisabled(closeBtn)) {
        closeBtn.click();
        return JSON.stringify({ok: true, used_button: true});
    }
    const CLOSE_LABELS = new Set(["dismiss", "close", "关闭", "關閉"]);
    for (const cand of dlg.querySelectorAll('button, ytcp-button, tp-yt-paper-button, [role="button"]')) {
        if (!isVisible(cand) || isDisabled(cand)) continue;
        const aria = norm(cand.getAttribute && cand.getAttribute("aria-label"));
        const labelAttr = norm(cand.getAttribute && cand.getAttribute("label"));
        const text = norm(cand.textContent);
        if (CLOSE_LABELS.has(aria) || CLOSE_LABELS.has(labelAttr) || CLOSE_LABELS.has(text)) {
            cand.click();
            return JSON.stringify({ok: true, used_button: true});
        }
    }
    const FEATURE_NOTICE_RE = /you'?re all set|can (?:already )?use this feature|try refreshing|what'?s new|new feature|introducing|大功告成|已经可以使用此功能|已經可以使用此功能|请尝试刷新页面|請嘗試重新整理|新功能|功能更新/i;
    const DESTRUCTIVE_RE = /delete|remove|discard|permanently|删除|刪除|放弃|放棄|永久/i;
    const modalText = modal.text || "";
    if (FEATURE_NOTICE_RE.test(modalText) && !DESTRUCTIVE_RE.test(modalText)) {
        const ACK_LABELS = new Set(["知道了", "我知道了", "got it", "ok", "确定", "確定"]);
        for (const cand of dlg.querySelectorAll('button, ytcp-button, tp-yt-paper-button, [role="button"]')) {
            if (!isVisible(cand) || isDisabled(cand)) continue;
            const aria = norm(cand.getAttribute && cand.getAttribute("aria-label"));
            const labelAttr = norm(cand.getAttribute && cand.getAttribute("label"));
            const text = norm(cand.textContent);
            if (ACK_LABELS.has(aria) || ACK_LABELS.has(labelAttr) || ACK_LABELS.has(text)) {
                cand.click();
                return JSON.stringify({ok: true, used_button: true});
            }
        }
    }
    if (receipts.length) return JSON.stringify({ok: false, error: "refused Escape while a submission receipt is open"});
    return JSON.stringify({ok: true, used_button: false});
}
