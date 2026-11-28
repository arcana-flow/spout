(title, desc, audience) => {/* studio-wizard-helpers */
    const dlg = document.querySelector("ytcp-uploads-dialog");
    const root = (dlg && isWizardDialogVisible(dlg)) ? dlg : document;
    const boxes = [...root.querySelectorAll('#textbox[contenteditable="true"]')].filter(isUsable);
    const titleBox = boxes[0]
        || [...root.querySelectorAll('[aria-label*="title" i][contenteditable="true"], [aria-label*="标题"][contenteditable="true"], [aria-label*="標題"][contenteditable="true"], input[name="title"]')].find(isUsable)
        || null;
    if (!titleBox) return JSON.stringify({ok: false, error: "missing title input in Studio details step"});
    const descBox = boxes[1]
        || [...root.querySelectorAll('[aria-label*="description" i][contenteditable="true"], [aria-label*="说明"][contenteditable="true"], [aria-label*="介绍"][contenteditable="true"], [aria-label*="說明"][contenteditable="true"], textarea[name="description"]')].find(isUsable)
        || null;
    if (desc.trim() && !descBox) return JSON.stringify({ok: false, error: "missing description input in Studio details step"});
    const fieldText = (field) => field.tagName === "INPUT" || field.tagName === "TEXTAREA" ? "value" : "innerText";
    const append = (field, addition, separator) => {
        if (!field || !addition.trim()) return null;
        const current = field[fieldText(field)].trimEnd();
        const suffix = addition.trimEnd();
        if (current === suffix || current.endsWith(separator + suffix)) return null;
        return current ? current + separator + suffix : suffix;
    };
    const nextTitle = append(titleBox, title, " ");
    if (nextTitle !== null && nextTitle.length > 100) {
        return JSON.stringify({ok: false, error: "appended title exceeds the 100-character limit"});
    }
    const nextDescription = append(descBox, desc, "\n\n");
    for (const [field, value] of [[titleBox, nextTitle], [descBox, nextDescription]]) {
        if (value === null) continue;
        field[fieldText(field)] = value;
        field.dispatchEvent(new Event("input", {bubbles: true}));
        field.dispatchEvent(new Event("change", {bubbles: true}));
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
