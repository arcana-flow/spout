# Spout

Spout helps users upload videos from a personal computer to video platforms.

## Language

**Platform**  
A service that accepts and hosts videos. YouTube is the first supported platform.

**Target Channel**  
The channel on a platform that receives an upload.

**Authorized Channel**  
A channel the user has authorized Spout to upload to. Users can select it by name, and the channel ID identifies it uniquely.

**Upload**  
The operation of submitting one video and its metadata to one target channel on one platform.

**Upload Route**

A way to carry out an upload for its target channel. Each upload has one route selected when it is submitted.

**Visibility**  
The audience the user selects for an uploaded video. The options are private, unlisted, and public.

**Background Job**  
An upload that can continue after the user leaves the terminal session and can be tracked by its job ID.

**Upload Checkpoint**

A record of one upload's progress that can be used to resume that upload or verify the outcome of an interrupted submission. When using Spout as a library, the caller saves checkpoints and decides when to resume.

**Mid-roll Ad Slot**  
A point during video playback where the platform may serve an ad. The platform decides whether to serve an ad there.

**Partial Success**  
An upload outcome in which the platform created the video but setting its thumbnail, ad slots, or visibility failed. The result includes the video ID so the unfinished settings can be completed.
