An animated WebP with a lossy frame with alpha coded at another size than
the frame states now fails as undecodable, where it mostly answered `500`
(issue #TBD). Such a frame reaches image-webp, which decodes the frames
that libwebp's frame walk hands back, and image-webp, in 0.2.4 and in
0.2.5, compares the two sizes for a frame without alpha but not for this
one: its decoder mostly stopped with a panic while it converted the frame's
colours, and a render, a watermark and an upload of the file answered
`500`; for some sizes it decoded the frame at the wrong size instead, and
the render answered `200` with whatever pixels that gave. The panic was
contained, so later requests were served. The nightly fuzz run found two
such files, of a few hundred bytes. The engine now reads each frame's size
from its headers before image-webp runs and refuses such a frame as
image-webp refuses one without alpha: a render and a watermark answer `502`
and an upload `415`, and the log line names the frame, as in `WebP frame 1
states 1x3 and its lossy stream codes 2x3: inconsistent image sizes`. An SVG
that embeds such a file as an image now draws without it, where its render
answered `502`. Every other WebP decodes to the same pixels as before, and
renders keep their bytes.
