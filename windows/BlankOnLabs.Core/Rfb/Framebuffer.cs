namespace BlankOnLabs.Core.Rfb;

/// <summary>
/// The client's copy of the remote screen: 32 bpp, memory order B,G,R,X
/// (WPF's <c>PixelFormats.Bgr32</c>), stride = width * 4.
/// </summary>
public sealed class Framebuffer
{
    public const int Bpp = 4;

    public Framebuffer(int width, int height)
    {
        Width = width;
        Height = height;
        Data = new byte[width * height * Bpp];
    }

    public int Width { get; private set; }
    public int Height { get; private set; }
    public byte[] Data { get; private set; }
    public int Stride => Width * Bpp;

    /// <summary>Resizes, clearing to black.</summary>
    public void Resize(int width, int height)
    {
        Width = width;
        Height = height;
        Data = new byte[width * height * Bpp];
    }

    /// <summary>Clips a rectangle to the framebuffer; returns the visible width/height.</summary>
    private (int W, int H) Clip(int x, int y, int w, int h) =>
        (Math.Max(0, Math.Min(w, Width - x)), Math.Max(0, Math.Min(h, Height - y)));

    /// <summary>
    /// Writes <paramref name="w"/>×<paramref name="h"/> pixels (tightly
    /// packed, 4 bytes each) at (x, y). Parts outside are dropped.
    /// </summary>
    public void ApplyRaw(int x, int y, int w, int h, ReadOnlySpan<byte> data)
    {
        var srcStride = w * Bpp;
        var (cw, ch) = Clip(x, y, w, h);
        var stride = Stride;
        for (var row = 0; row < ch; row++)
        {
            data.Slice(row * srcStride, cw * Bpp).CopyTo(Data.AsSpan((y + row) * stride + x * Bpp, cw * Bpp));
        }
    }

    /// <summary>Copies the w×h rectangle at (sx, sy) to (dx, dy). Source and destination may overlap.</summary>
    public void CopyRect(int sx, int sy, int dx, int dy, int w, int h)
    {
        var (sw, sh) = Clip(sx, sy, w, h);
        var (dw, dh) = Clip(dx, dy, w, h);
        var (cw, ch) = (Math.Min(sw, dw), Math.Min(sh, dh));
        if (cw == 0 || ch == 0)
        {
            return;
        }
        var stride = Stride;
        void Row(int row)
        {
            var src = (sy + row) * stride + sx * Bpp;
            var dst = (dy + row) * stride + dx * Bpp;
            // Span.CopyTo is memmove: overlap within a row is fine.
            Data.AsSpan(src, cw * Bpp).CopyTo(Data.AsSpan(dst, cw * Bpp));
        }
        // Moving down: copy bottom rows first so sources aren't overwritten.
        if (dy > sy)
        {
            for (var row = ch - 1; row >= 0; row--)
            {
                Row(row);
            }
        }
        else
        {
            for (var row = 0; row < ch; row++)
            {
                Row(row);
            }
        }
    }
}

/// <summary>The guest's pointer: BGRA pixels (straight alpha, WPF's Bgra32), and its hotspot.</summary>
public sealed record CursorImage(int Width, int Height, int HotX, int HotY, byte[] Bgra)
{
    /// <summary>Nothing to show (the guest hid its pointer).</summary>
    public bool IsEmpty
    {
        get
        {
            if (Width == 0 || Height == 0)
            {
                return true;
            }
            for (var i = 3; i < Bgra.Length; i += 4)
            {
                if (Bgra[i] != 0)
                {
                    return false;
                }
            }
            return true;
        }
    }

    /// <summary>
    /// Decodes a Cursor pseudo-encoding rectangle: w*h pixels in our pixel
    /// format (B,G,R,X), then a 1-bit mask, rows padded to whole bytes, MSB first.
    /// </summary>
    public static CursorImage Decode(int w, int h, int hotX, int hotY, ReadOnlySpan<byte> pixels, ReadOnlySpan<byte> mask)
    {
        var row = (w + 7) / 8;
        var bgra = new byte[w * h * 4];
        for (var y = 0; y < h; y++)
        {
            for (var x = 0; x < w; x++)
            {
                var p = (y * w + x) * 4;
                var on = (mask[y * row + x / 8] & (0x80 >> (x % 8))) != 0;
                bgra[p] = pixels[p];
                bgra[p + 1] = pixels[p + 1];
                bgra[p + 2] = pixels[p + 2];
                bgra[p + 3] = on ? (byte)255 : (byte)0;
            }
        }
        return new CursorImage(w, h, hotX, hotY, bgra);
    }
}

/// <summary>What the server said in ServerInit.</summary>
public sealed record ServerInit(int Width, int Height, string Name);
