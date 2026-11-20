# Use a local serial background queue

Spout persists a submitted background job in SQLite and ensures that a worker detached from the terminal is running. It reports success and returns the job ID once it confirms an existing worker is running or a new worker reports readiness. The job may still be queued. If the worker fails to start, Spout returns the job ID and reports that the job was saved and the queue is idle.

The worker executes one background job at a time in submission order and exits when the queue is empty. Serial execution limits contention for upload bandwidth. An on-demand worker avoids a persistent service. After a reboot, queued jobs retain their order and the next background submission starts the worker.

Foreground uploads also receive a persistent job record and ID. They start immediately and can run alongside the background queue. Explicit retries enter the background queue.

Each job binds to the channel ID at submission and records the absolute paths of the source video and any thumbnail. Before execution, Spout checks whether the files are available and whether they have changed. Job records include status, progress, and outcome. Users can list, inspect, wait for, cancel, and retry jobs.

Cancellation preserves any video the platform already created. If video creation cannot be confirmed, the upload outcome is recorded as unconfirmed. A retry creates a new record linked to the original job. If creation did not occur, the retry can upload again. If there is a video ID, it reuses that video, resumes from the unfinished settings, and applies the original visibility once thumbnail and ad slot handling is complete. An unconfirmed outcome requires checking the platform before retrying.
