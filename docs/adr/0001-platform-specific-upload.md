# Let each platform determine its upload method

Spout selects the upload implementation based on the target platform. The CLI and background jobs share submission and result models, while each implementation owns authorization, video transfer, and platform-specific settings. Bilibili's upload method will be decided when it is added.

The original YouTube implementation uses reqwest and the official YouTube Data API resumable upload protocol. [ADR 0005](0005-youtube-studio-primary-route.md) changes the route priority for YouTube. On the API route, progress reflects bytes acknowledged by YouTube. If the network connection drops during execution, Spout queries the existing session and resumes from the acknowledged offset.

YouTube Shorts compatibility, including Shorts-specific thumbnail handling and verification, is outside the v1 scope.

Background uploads continue after the terminal closes. After a reboot, job history is retained and unfinished running jobs are marked interrupted. Resuming the same upload session across reboots is deferred.

## YouTube mid-roll ad slots

After uploading the video, Spout sets ad slots through the YouTube Content ID API when the current authorization permits changing that video's advertising settings. Supplied timestamps create manual slots. If none are supplied, Spout enables automatic slots. When permission is explicitly unavailable, Spout skips ad placement and returns the YouTube Studio edit link. If setting ad slots fails, Spout reports the error and preserves the uploaded video ID.

## YouTube visibility

Spout uploads the video as private, then applies the requested visibility after thumbnail and ad slot handling finishes. Skipping ad placement because permission is unavailable allows the visibility change to proceed. If either setting fails, the video stays private and Spout returns partial success and a YouTube Studio edit link. A failed visibility change also returns partial success and preserves the video ID so that step can be retried independently.
