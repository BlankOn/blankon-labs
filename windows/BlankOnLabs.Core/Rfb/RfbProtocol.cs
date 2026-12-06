using System.Buffers.Binary;
using System.Text;

namespace BlankOnLabs.Core.Rfb;

/// <summary>A VNC protocol problem; the message is for people (shown in the screen window).</summary>
public sealed class RfbException(string message, Exception? inner = null) : Exception(message, inner);

/// <summary>
/// A minimal VNC (RFB, RFC 6143) client, ported from crates/gui/src/vnc.rs:
/// protocol 3.3/3.7/3.8, security type None, Raw and CopyRect encodings,
/// the DesktopSize and Cursor pseudo-encodings. Pure: runs over any
/// <see cref="Stream"/>.
/// </summary>
public static class RfbProtocol
{
    public const int EncRaw = 0;
    public const int EncCopyRect = 1;
    public const int EncDesktopSize = -223;
    public const int EncCursor = -239;

    /// <summary>The encodings we ask for, in order of preference.</summary>
    public static readonly int[] Encodings = [EncRaw, EncCopyRect, EncDesktopSize, EncCursor];

    /// <summary>SetPixelFormat: 32 bpp, depth 24, little endian, true colour, max 255, shifts r16 g8 b0: pixels arrive as B,G,R,X.</summary>
    public static byte[] SetPixelFormat() =>
        [0, 0, 0, 0, 32, 24, 0, 1, 0, 255, 0, 255, 0, 255, 16, 8, 0, 0, 0, 0];

    public static byte[] SetEncodings(IReadOnlyList<int> encodings)
    {
        var m = new byte[4 + 4 * encodings.Count];
        m[0] = 2;
        BinaryPrimitives.WriteUInt16BigEndian(m.AsSpan(2), (ushort)encodings.Count);
        for (var i = 0; i < encodings.Count; i++)
        {
            BinaryPrimitives.WriteInt32BigEndian(m.AsSpan(4 + 4 * i), encodings[i]);
        }
        return m;
    }

    public static byte[] UpdateRequest(bool incremental, int x, int y, int w, int h)
    {
        var m = new byte[10];
        m[0] = 3;
        m[1] = incremental ? (byte)1 : (byte)0;
        BinaryPrimitives.WriteUInt16BigEndian(m.AsSpan(2), (ushort)x);
        BinaryPrimitives.WriteUInt16BigEndian(m.AsSpan(4), (ushort)y);
        BinaryPrimitives.WriteUInt16BigEndian(m.AsSpan(6), (ushort)w);
        BinaryPrimitives.WriteUInt16BigEndian(m.AsSpan(8), (ushort)h);
        return m;
    }

    public static byte[] Key(bool down, uint keysym)
    {
        var m = new byte[8];
        m[0] = 4;
        m[1] = down ? (byte)1 : (byte)0;
        BinaryPrimitives.WriteUInt32BigEndian(m.AsSpan(4), keysym);
        return m;
    }

    public static byte[] Pointer(byte mask, int x, int y)
    {
        var m = new byte[6];
        m[0] = 5;
        m[1] = mask;
        BinaryPrimitives.WriteUInt16BigEndian(m.AsSpan(2), (ushort)x);
        BinaryPrimitives.WriteUInt16BigEndian(m.AsSpan(4), (ushort)y);
        return m;
    }

    /// <summary>
    /// Maps a framebuffer of fw×fh into a ww×wh area, keeping the aspect
    /// ratio and centring it (letterbox). Returns (offset x, offset y, scale).
    /// </summary>
    public static (double OffsetX, double OffsetY, double Scale) Fit(double ww, double wh, double fw, double fh)
    {
        if (fw <= 0 || fh <= 0 || ww <= 0 || wh <= 0)
        {
            return (0, 0, 1);
        }
        var scale = Math.Min(ww / fw, wh / fh);
        return ((ww - fw * scale) / 2, (wh - fh * scale) / 2, scale);
    }

    /// <summary>View coordinates → framebuffer pixel, clamped to the screen.</summary>
    public static (int X, int Y) ViewToFramebuffer(double x, double y, double ww, double wh, int fw, int fh)
    {
        var (ox, oy, s) = Fit(ww, wh, fw, fh);
        static int Clamp(double v, int max) => (int)Math.Clamp(Math.Floor(v), 0, Math.Max(0, max - 1));
        return (Clamp((x - ox) / s, fw), Clamp((y - oy) / s, fh));
    }

    // ------------------------------------------------------------- handshake

    /// <summary>Runs the handshake up to and including ServerInit.</summary>
    public static Task<ServerInit> HandshakeAsync(Stream s, CancellationToken ct = default) =>
        HandshakeAsync(new RfbReader(s), s, ct);

    internal static async Task<ServerInit> HandshakeAsync(RfbReader r, Stream w, CancellationToken ct)
    {
        var ver = new byte[12];
        try
        {
            await r.ReadExactAsync(ver, ct).ConfigureAwait(false);
        }
        catch (EndOfStreamException e)
        {
            throw new RfbException("the screen connection closed before it started (is the VM running?)", e);
        }
        var text = Encoding.ASCII.GetString(ver);
        int major = 0, minor = 0;
        var ok = text.StartsWith("RFB ", StringComparison.Ordinal) && text.EndsWith('\n') &&
                 text[4..].TrimEnd().Split('.') is [var a, var b] &&
                 int.TryParse(a, out major) && int.TryParse(b, out minor);
        if (!ok)
        {
            throw new RfbException($"not a VNC server (got “{Printable(ver)}”)");
        }
        if (major < 3)
        {
            throw new RfbException($"unsupported RFB version {major}.{minor}");
        }
        var use = (major, minor) switch
        {
            (3, < 7) => 3,
            (3, 7) => 7,
            _ => 8,
        };
        await w.WriteAsync(Encoding.ASCII.GetBytes($"RFB 003.00{use}\n"), ct).ConfigureAwait(false);
        await w.FlushAsync(ct).ConfigureAwait(false);

        if (use == 3)
        {
            switch (await r.U32Async(ct).ConfigureAwait(false))
            {
                case 0:
                    throw new RfbException($"server refused the connection: {await ReasonAsync(r, ct).ConfigureAwait(false)}");
                case 1:
                    break;
                case 2:
                    throw new RfbException("the VNC server wants a password, which is not supported");
                case var t:
                    throw new RfbException($"unsupported VNC security type {t}");
            }
        }
        else
        {
            var n = await r.U8Async(ct).ConfigureAwait(false);
            if (n == 0)
            {
                throw new RfbException($"server refused the connection: {await ReasonAsync(r, ct).ConfigureAwait(false)}");
            }
            var types = new byte[n];
            await r.ReadExactAsync(types, ct).ConfigureAwait(false);
            if (!types.Contains((byte)1))
            {
                throw new RfbException($"the VNC server offers no supported security type (offered {string.Join(", ", types)}; only None is supported)");
            }
            await w.WriteAsync(new byte[] { 1 }, ct).ConfigureAwait(false);
            await w.FlushAsync(ct).ConfigureAwait(false);
            if (use == 8)
            {
                if (await r.U32Async(ct).ConfigureAwait(false) != 0)
                {
                    throw new RfbException($"VNC security handshake failed: {await ReasonAsync(r, ct).ConfigureAwait(false)}");
                }
            }
        }

        await w.WriteAsync(new byte[] { 1 }, ct).ConfigureAwait(false); // ClientInit: shared
        await w.FlushAsync(ct).ConfigureAwait(false);
        var width = await r.U16Async(ct).ConfigureAwait(false);
        var height = await r.U16Async(ct).ConfigureAwait(false);
        await r.SkipAsync(16, ct).ConfigureAwait(false); // the server's pixel format: we set ours
        var len = await r.U32Async(ct).ConfigureAwait(false);
        var keep = (int)Math.Min(len, 64 * 1024);
        var name = new byte[keep];
        await r.ReadExactAsync(name, ct).ConfigureAwait(false);
        await r.SkipAsync(len - keep, ct).ConfigureAwait(false);
        return new ServerInit(width, height, Encoding.UTF8.GetString(name));
    }

    private static string Printable(byte[] b) =>
        new(b.Select(c => c is >= 32 and < 127 ? (char)c : '?').ToArray());

    private static async Task<string> ReasonAsync(RfbReader r, CancellationToken ct)
    {
        try
        {
            var len = await r.U32Async(ct).ConfigureAwait(false);
            var buf = new byte[Math.Min(len, 64 * 1024)];
            await r.ReadExactAsync(buf, ct).ConfigureAwait(false);
            return Encoding.UTF8.GetString(buf);
        }
        catch (Exception e) when (e is EndOfStreamException or IOException)
        {
            return "no reason given";
        }
    }

    // -------------------------------------------------------- server messages

    internal enum MessageKind
    {
        Update,
        Other,
        Eof,
    }

    /// <summary>What <see cref="ReadMessageAsync"/> found.</summary>
    internal readonly record struct Message(MessageKind Kind, bool Resized = false, CursorImage? Cursor = null);

    /// <summary>Reads one server message, applying framebuffer updates to <paramref name="fb"/>.</summary>
    internal static async Task<Message> ReadMessageAsync(RfbReader r, Framebuffer fb, CancellationToken ct)
    {
        if (await r.AtEndAsync(ct).ConfigureAwait(false))
        {
            return new Message(MessageKind.Eof);
        }
        var type = await r.U8Async(ct).ConfigureAwait(false);
        switch (type)
        {
            case 0:
            {
                await r.U8Async(ct).ConfigureAwait(false);
                int n = await r.U16Async(ct).ConfigureAwait(false);
                var resized = false;
                CursorImage? cursor = null;
                for (var i = 0; i < n; i++)
                {
                    int x = await r.U16Async(ct).ConfigureAwait(false);
                    int y = await r.U16Async(ct).ConfigureAwait(false);
                    int w = await r.U16Async(ct).ConfigureAwait(false);
                    int h = await r.U16Async(ct).ConfigureAwait(false);
                    var enc = await r.I32Async(ct).ConfigureAwait(false);
                    switch (enc)
                    {
                        case EncRaw:
                            await r.ReadRawAsync(fb, x, y, w, h, ct).ConfigureAwait(false);
                            break;
                        case EncCopyRect:
                        {
                            int sx = await r.U16Async(ct).ConfigureAwait(false);
                            int sy = await r.U16Async(ct).ConfigureAwait(false);
                            fb.CopyRect(sx, sy, x, y, w, h);
                            break;
                        }
                        case EncDesktopSize:
                            fb.Resize(w, h);
                            resized = true;
                            break;
                        case EncCursor:
                        {
                            // x, y are the hotspot.
                            var pixels = new byte[w * h * Framebuffer.Bpp];
                            await r.ReadExactAsync(pixels, ct).ConfigureAwait(false);
                            var mask = new byte[(w + 7) / 8 * h];
                            await r.ReadExactAsync(mask, ct).ConfigureAwait(false);
                            cursor = CursorImage.Decode(w, h, Math.Min(x, Math.Max(0, w - 1)), Math.Min(y, Math.Max(0, h - 1)), pixels, mask);
                            break;
                        }
                        default:
                            throw new RfbException($"server sent unsupported encoding {enc}");
                    }
                }
                return new Message(MessageKind.Update, resized, cursor);
            }
            case 1:
            {
                // SetColourMapEntries: padding, first colour, count, 6 bytes each.
                await r.U8Async(ct).ConfigureAwait(false);
                await r.U16Async(ct).ConfigureAwait(false);
                int n = await r.U16Async(ct).ConfigureAwait(false);
                await r.SkipAsync(n * 6L, ct).ConfigureAwait(false);
                return new Message(MessageKind.Other);
            }
            case 2:
                return new Message(MessageKind.Other); // Bell
            case 3:
            {
                // ServerCutText: 3 padding bytes, length, text.
                await r.SkipAsync(3, ct).ConfigureAwait(false);
                var len = await r.U32Async(ct).ConfigureAwait(false);
                await r.SkipAsync(len, ct).ConfigureAwait(false);
                return new Message(MessageKind.Other);
            }
            default:
                throw new RfbException($"server sent unknown message type {type}");
        }
    }
}

/// <summary>Buffered big-endian reads from a stream that is written concurrently (so not a BufferedStream).</summary>
internal sealed class RfbReader(Stream s)
{
    private readonly byte[] _buf = new byte[256 * 1024];
    private int _pos;
    private int _len;

    private int Available => _len - _pos;

    /// <summary>Makes at least <paramref name="need"/> bytes (≤ buffer size) available; EndOfStreamException if the stream ends first.</summary>
    private async ValueTask FillAsync(int need, CancellationToken ct)
    {
        if (Available >= need)
        {
            return;
        }
        if (_pos > 0)
        {
            Buffer.BlockCopy(_buf, _pos, _buf, 0, Available);
            _len = Available;
            _pos = 0;
        }
        while (_len < need)
        {
            var n = await s.ReadAsync(_buf.AsMemory(_len), ct).ConfigureAwait(false);
            if (n == 0)
            {
                throw new EndOfStreamException("the VNC stream ended in the middle of a message");
            }
            _len += n;
        }
    }

    /// <summary>True if the stream ended cleanly before a new message.</summary>
    public async ValueTask<bool> AtEndAsync(CancellationToken ct)
    {
        if (Available > 0)
        {
            return false;
        }
        _pos = _len = 0;
        var n = await s.ReadAsync(_buf, ct).ConfigureAwait(false);
        _len = n;
        return n == 0;
    }

    public async ValueTask<byte> U8Async(CancellationToken ct)
    {
        await FillAsync(1, ct).ConfigureAwait(false);
        return _buf[_pos++];
    }

    public async ValueTask<ushort> U16Async(CancellationToken ct)
    {
        await FillAsync(2, ct).ConfigureAwait(false);
        var v = BinaryPrimitives.ReadUInt16BigEndian(_buf.AsSpan(_pos));
        _pos += 2;
        return v;
    }

    public async ValueTask<uint> U32Async(CancellationToken ct)
    {
        await FillAsync(4, ct).ConfigureAwait(false);
        var v = BinaryPrimitives.ReadUInt32BigEndian(_buf.AsSpan(_pos));
        _pos += 4;
        return v;
    }

    public async ValueTask<int> I32Async(CancellationToken ct) => unchecked((int)await U32Async(ct).ConfigureAwait(false));

    public async ValueTask ReadExactAsync(Memory<byte> dst, CancellationToken ct)
    {
        while (dst.Length > 0)
        {
            if (Available == 0)
            {
                await FillAsync(Math.Min(dst.Length, _buf.Length), ct).ConfigureAwait(false);
            }
            var n = Math.Min(Available, dst.Length);
            _buf.AsMemory(_pos, n).CopyTo(dst);
            _pos += n;
            dst = dst[n..];
        }
    }

    public async ValueTask SkipAsync(long n, CancellationToken ct)
    {
        while (n > 0)
        {
            if (Available == 0)
            {
                await FillAsync(1, ct).ConfigureAwait(false);
            }
            var k = (int)Math.Min(Available, n);
            _pos += k;
            n -= k;
        }
    }

    /// <summary>A Raw rectangle, row by row straight into the framebuffer (no whole-rectangle copy).</summary>
    public async ValueTask ReadRawAsync(Framebuffer fb, int x, int y, int w, int h, CancellationToken ct)
    {
        var rowBytes = w * Framebuffer.Bpp;
        if (rowBytes > _buf.Length)
        {
            // Wider than our buffer (> 65536 px): fall back to one big copy.
            var all = new byte[rowBytes * h];
            await ReadExactAsync(all, ct).ConfigureAwait(false);
            fb.ApplyRaw(x, y, w, h, all);
            return;
        }
        for (var row = 0; row < h; row++)
        {
            await FillAsync(rowBytes, ct).ConfigureAwait(false);
            fb.ApplyRaw(x, y + row, w, 1, _buf.AsSpan(_pos, rowBytes));
            _pos += rowBytes;
        }
    }
}
