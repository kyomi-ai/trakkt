// SPDX-License-Identifier: AGPL-3.0-or-later

// Screen capture for feedback reports.

export async function captureScreenshot() {
    const stream = await navigator.mediaDevices.getDisplayMedia({
        video: { displaySurface: 'browser' },
        preferCurrentTab: true,
    });
    const track = stream.getVideoTracks()[0];

    // Create a video element to capture a frame
    const video = document.createElement('video');
    video.srcObject = stream;
    video.autoplay = true;
    await new Promise(resolve => { video.onloadeddata = resolve; });
    // Small delay to ensure the frame is fully rendered
    await new Promise(resolve => setTimeout(resolve, 100));

    const canvas = document.createElement('canvas');
    canvas.width = video.videoWidth;
    canvas.height = video.videoHeight;
    const ctx = canvas.getContext('2d');
    ctx.drawImage(video, 0, 0);

    stream.getTracks().forEach(t => t.stop());

    return canvas.toDataURL('image/jpeg', 0.85);
}
