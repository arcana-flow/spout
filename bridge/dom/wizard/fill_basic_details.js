(title, desc, audience) => {/* studio-wizard-helpers */
    const dlg = document.querySelector("ytcp-uploads-dialog");
    const root = (dlg && isWizardDialogVisible(dlg)) ? dlg : document;
    const boxes = [...root.querySelectorAll('#textbox[contenteditable="true"]')].filter(isUsable);
    const titleBox = boxes[0]
        || [...root.querySelectorAll('[aria-label*="title" i][contenteditable="true"], [aria-label*="标题"][contenteditable="true"], [aria-label*="標題"][contenteditable="true"], input[name="title"]')].find(isUsable)
        || null;
    if (!titleBox) return JSON.stringify({ok: false, error: "missing title input in Studio details step"});
    if (titleBox.tagName === "INPUT" || titleBox.tagName === "TEXTAREA") titleBox.value = title;
    else titleBox.textContent = title;
    titleBox.dispatchEvent(new Event("input", {bubbles: true}));
    titleBox.dispatchEvent(new Event("change", {bubbles: true}));

    const descBox = boxes[1]
        || [...root.querySelectorAll('[aria-label*="description" i][contenteditable="true"], [aria-label*="说明"][contenteditable="true"], [aria-label*="介绍"][contenteditable="true"], [aria-label*="說明"][contenteditable="true"], textarea[name="description"]')].find(isUsable)
        || null;
    if (desc && !descBox) return JSON.stringify({ok: false, error: "missing description input in Studio details step"});
    if (descBox) {
        if (descBox.tagName === "INPUT" || descBox.tagName === "TEXTAREA") descBox.value = desc;
        else descBox.textContent = desc;
        descBox.dispatchEvent(new Event("input", {bubbles: true}));
        descBox.dispatchEvent(new Event("change", {bubbles: true}));
    }

    // Apply explicit COPPA / Made for Kids audience intent when the Studio audience radio group is present
    // (or fail closed when explicitly requesting made_for_kids and controls are missing).
    if (audience === "made_for_kids" || audience === "not_made_for_kids") {
        const mfkRadio = root.querySelector('tp-yt-paper-radio-button[name="VIDEO_MADE_FOR_KIDS_MFK"]');
        const notMfkRadio = root.querySelector('tp-yt-paper-radio-button[name="VIDEO_MADE_FOR_KIDS_NOT_MFK"]');
        const hasAudienceGroup = Boolean(mfkRadio || notMfkRadio);
        const targetName = audience === "made_for_kids"
            ? "VIDEO_MADE_FOR_KIDS_MFK"
            : "VIDEO_MADE_FOR_KIDS_NOT_MFK";
        const radio = audience === "made_for_kids" ? mfkRadio : notMfkRadio;
        if (hasAudienceGroup || audience === "made_for_kids") {
            if (!radio || !isUsable(radio)) {
                return JSON.stringify({ok: false, error: `missing required audience control (${targetName})`});
            }
            const alreadyChecked = radio.hasAttribute("checked") || radio.getAttribute("aria-checked") === "true" || radio.checked === true;
            if (!alreadyChecked) radio.click();
        }
    }
    return JSON.stringify({ok: true});
}
