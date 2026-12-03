# Spout

Spout uploads videos and their metadata to video platforms. See [GLOSSARY.md](GLOSSARY.md) for the shared upload terminology.

## Language

**Bilibili Video Chapter**:
A titled time range within one Bilibili video part that appears in the player's chapter navigation.
_Avoid_: Collection section, video part

**Bilibili Video Part**:
An individual video timeline within a Bilibili archive, identified by its CID.

**Chapter Timeline**:
A text list with one chapter start time and title per line, such as `00:00 开场`.

## Relationships

- A **Bilibili Video Part** can have multiple **Bilibili Video Chapters**.
- A **Bilibili Video Part** can have a CID and saved chapters before archive submission.
- Each entry in a **Chapter Timeline** defines the start and title of one **Bilibili Video Chapter**.

## Example dialogue

> **Dev:** “Does setting chapters require an existing archive?”
> **Domain expert:** “Bilibili accepts chapter settings for the video part's CID before we submit the archive.”
