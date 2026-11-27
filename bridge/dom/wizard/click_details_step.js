() => {/* studio-wizard-helpers */
    const dlg = document.querySelector("ytcp-uploads-dialog");
    if (!dlg || !isWizardDialogVisible(dlg)) {
        return JSON.stringify({ok: false, clicked: false});
    }
    const candidates = dlg.querySelectorAll('ytcp-stepper [test-id="DETAILS"], ytcp-stepper #step-badge-0, [step-id="DETAILS"]');
    for (const btn of candidates) {
        if (isUsable(btn) && hasNonZeroRect(btn)) {
            btn.click();
            return JSON.stringify({ok: true, clicked: true});
        }
    }
    return JSON.stringify({ok: false, clicked: false});
}
