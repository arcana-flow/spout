() => {/* studio-wizard-helpers */
    const postFileTransitionReady = true;
    const dlg = document.querySelector("ytcp-uploads-dialog");
    const dlgOpen = Boolean(dlg && isWizardDialogVisible(dlg));
    const root = dlgOpen ? dlg : document;
    const boxes = [...root.querySelectorAll('#textbox[contenteditable="true"]')].filter(isUsable);
    const titleBox = boxes[0]
        || [...root.querySelectorAll('[aria-label*="title" i][contenteditable="true"], [aria-label*="标题"][contenteditable="true"], [aria-label*="標題"][contenteditable="true"], input[name="title"]')].find(isUsable)
        || null;
    const descBox = boxes[1]
        || [...root.querySelectorAll('[aria-label*="description" i][contenteditable="true"], [aria-label*="说明"][contenteditable="true"], [aria-label*="介绍"][contenteditable="true"], [aria-label*="說明"][contenteditable="true"], textarea[name="description"]')].find(isUsable)
        || null;
    const link = root.querySelector('a#video-link[href*="youtu.be/"], a#video-link[href*="youtube.com/watch?v="], a[href*="youtu.be/"], a[href*="youtube.com/watch?v="], a[href*="/video/"]');
    const propVid = dlgOpen && (
        (typeof dlg.videoId === "string" && /^[A-Za-z0-9_-]{4,32}$/.test(dlg.videoId.trim()))
        || (dlg.video && typeof dlg.video === "object" && typeof (dlg.video.videoId || dlg.video.id) === "string" && /^[A-Za-z0-9_-]{4,32}$/.test(String(dlg.video.videoId || dlg.video.id).trim()))
    );
    const hasDraftId = Boolean(
        propVid
        || (dlgOpen && link && /(?:youtu\.be\/|v=|\/video\/)([A-Za-z0-9_-]{4,32})/.test(link.getAttribute("href") || ""))
    );
    const pickerEl = document.querySelector('ytcp-uploads-file-picker, input[type="file"][name="Filedata"]');
    const pickerHost = pickerEl && pickerEl.closest ? pickerEl.closest("ytcp-uploads-dialog, ytcp-uploads-file-picker") : pickerEl;
    const hasFilePicker = Boolean(pickerEl && (!pickerHost || isWizardDialogVisible(pickerHost)) && !titleBox);
    let activeStepId = null;
    if (dlgOpen) {
        const activeBadge = dlg.querySelector('ytcp-stepper [active], [step-id][active], [aria-current="step"]');
        if (activeBadge) {
            activeStepId = (activeBadge.getAttribute("test-id") || activeBadge.getAttribute("step-id") || activeBadge.textContent || "").trim();
        }
    }
    const modal = findBlockingModal();
    return JSON.stringify({
        ok: postFileTransitionReady,
        dialog_open: dlgOpen,
        active_step: activeStepId,
        has_title: Boolean(titleBox),
        has_desc: Boolean(descBox),
        has_draft_id: hasDraftId,
        has_file_picker: hasFilePicker,
        blocking_dialog: modal ? modal.text : null
    });
}
