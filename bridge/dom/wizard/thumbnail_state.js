() => {/* studio-wizard-helpers */
    const modal = findBlockingModal();
    if (modal) return JSON.stringify({error: "blocking modal dialog: " + modal.text});
    const wizard = document.querySelector("ytcp-uploads-dialog");
    const thumbnail = wizard?.querySelector("ytcp-video-thumbnail-editor, ytcp-thumbnails-compact-editor");
    const busy = Boolean(thumbnail && Array.from(thumbnail.querySelectorAll(
        '[aria-busy="true"], [role="progressbar"], tp-yt-paper-spinner[active]'
    )).some(isVisible));
    const preview = thumbnail && Array.from(thumbnail.querySelectorAll("img"))
        .filter(img => isVisible(img) && img.complete && img.naturalWidth > 0)
        .map(img => img.currentSrc || img.src).join("|");
    return JSON.stringify({busy, preview});
}
