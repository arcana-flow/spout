() => {
/* studio-wizard-helpers */
                    const wizardRoot = document.querySelector('ytcp-uploads-dialog');
                    const receipts = Array.from(document.querySelectorAll(
                        'ytcp-video-share-dialog, ytcp-uploads-still-processing-dialog, [test-id="video-published-dialog"], [test-id="upload-confirmation-dialog"]'
                    )).filter(isWizardDialogVisible);
                    let dlg = null;
                    for (const cand of document.querySelectorAll('ytcp-dialog[open], tp-yt-paper-dialog[aria-modal="true"]')) {
                        if (cand === wizardRoot || receipts.some(receipt => receipt === cand || receipt.contains(cand))) continue;
                        if (wizardRoot && wizardRoot.contains && wizardRoot.contains(cand) && cand.id === 'dialog') continue;
                        if (isVisible(cand)) { dlg = cand; break; }
                    }
                    if (!dlg) return JSON.stringify({ok: false, error: 'no open modal dialog to dismiss'});
                    const closeBtn = dlg.querySelector('#close-button, [aria-label="Close"], [aria-label="关闭"], [aria-label="關閉"], ytcp-button[label="Dismiss"]');
                    if (closeBtn && isVisible(closeBtn) && !isDisabled(closeBtn)) {
                        closeBtn.click();
                        return JSON.stringify({ok: true, used_button: true});
                    }
                    if (receipts.length) return JSON.stringify({ok: false, error: "refused Escape while a submission receipt is open"});
                    return JSON.stringify({ok: true, used_button: false});
                }
