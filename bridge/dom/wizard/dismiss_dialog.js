() => {
/* studio-wizard-helpers */
                    const wizardRoot = document.querySelector('ytcp-uploads-dialog');
                    const receiptDialog = document.querySelector('ytcp-video-share-dialog, ytcp-uploads-still-processing-dialog');
                    let dlg = null;
                    for (const cand of document.querySelectorAll('ytcp-dialog[open], tp-yt-paper-dialog[aria-modal="true"]')) {
                        if (cand === receiptDialog || cand === wizardRoot) continue;
                        if (wizardRoot && wizardRoot.contains && wizardRoot.contains(cand) && cand.id === 'dialog') continue;
                        if (isVisible(cand)) { dlg = cand; break; }
                    }
                    if (!dlg) return JSON.stringify({ok: false, error: 'no open modal dialog to dismiss'});
                    const closeBtn = dlg.querySelector('#close-button, [aria-label="Close"], [aria-label="关闭"], [aria-label="關閉"], ytcp-button[label="Dismiss"]');
                    if (closeBtn && isVisible(closeBtn) && !isDisabled(closeBtn)) {
                        closeBtn.click();
                        return JSON.stringify({ok: true, used_button: true});
                    }
                    return JSON.stringify({ok: true, used_button: false});
                }
