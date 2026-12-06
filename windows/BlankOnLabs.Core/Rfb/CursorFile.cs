using System.Buffers.Binary;

namespace BlankOnLabs.Core.Rfb;

/// <summary>
/// The guest's pointer as a Windows .cur file (32-bit BGRA DIB with its
/// hotspot), which is what WPF's <c>new Cursor(Stream)</c> loads.
/// </summary>
public static class CursorFile
{
    /// <summary>Builds the .cur bytes for <paramref name="c"/> (at most 256×256; larger is cropped).</summary>
    public static byte[] Build(CursorImage c)
    {
        var w = Math.Min(c.Width, 256);
        var h = Math.Min(c.Height, 256);
        const int headerSize = 6 + 16; // ICONDIR + one ICONDIRENTRY
        const int infoSize = 40; // BITMAPINFOHEADER
        var xorSize = w * h * 4;
        var andStride = (w + 31) / 32 * 4; // 1 bpp rows padded to 32 bits
        var andSize = andStride * h;
        var imageSize = infoSize + xorSize + andSize;
        var b = new byte[headerSize + imageSize];
        var s = b.AsSpan();

        // ICONDIR: reserved, type 2 = cursor, one image.
        BinaryPrimitives.WriteUInt16LittleEndian(s[2..], 2);
        BinaryPrimitives.WriteUInt16LittleEndian(s[4..], 1);
        // ICONDIRENTRY: size (0 = 256), colours, reserved, hotspot x/y, bytes, offset.
        s[6] = (byte)(w == 256 ? 0 : w);
        s[7] = (byte)(h == 256 ? 0 : h);
        BinaryPrimitives.WriteUInt16LittleEndian(s[10..], (ushort)Math.Min(c.HotX, w - 1));
        BinaryPrimitives.WriteUInt16LittleEndian(s[12..], (ushort)Math.Min(c.HotY, h - 1));
        BinaryPrimitives.WriteUInt32LittleEndian(s[14..], (uint)imageSize);
        BinaryPrimitives.WriteUInt32LittleEndian(s[18..], headerSize);

        // BITMAPINFOHEADER: height counts the XOR and AND bitmaps together.
        var info = s[headerSize..];
        BinaryPrimitives.WriteUInt32LittleEndian(info, infoSize);
        BinaryPrimitives.WriteInt32LittleEndian(info[4..], w);
        BinaryPrimitives.WriteInt32LittleEndian(info[8..], h * 2);
        BinaryPrimitives.WriteUInt16LittleEndian(info[12..], 1); // planes
        BinaryPrimitives.WriteUInt16LittleEndian(info[14..], 32); // bits per pixel
        BinaryPrimitives.WriteUInt32LittleEndian(info[20..], (uint)(xorSize + andSize));

        // Pixels bottom-up, BGRA; the AND mask stays 0 (alpha decides).
        var px = info[infoSize..];
        for (var y = 0; y < h; y++)
        {
            var src = c.Bgra.AsSpan(y * c.Width * 4, w * 4);
            src.CopyTo(px[((h - 1 - y) * w * 4)..]);
        }
        return b;
    }
}
