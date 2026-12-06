using System.Threading.Channels;
using BlankOnLabs.Core.Rfb;

namespace BlankOnLabs.Core.Tests;

/// <summary>An in-memory pipe: what one end writes, the other reads.</summary>
public sealed class Pipe
{
    private readonly Channel<byte[]> _ch = Channel.CreateUnbounded<byte[]>();
    private byte[] _cur = [];
    private int _pos;

    public void Write(ReadOnlySpan<byte> data) => _ch.Writer.TryWrite(data.ToArray());
    public void Close() => _ch.Writer.TryComplete();

    public async ValueTask<int> ReadAsync(Memory<byte> buf, CancellationToken ct)
    {
        while (_pos >= _cur.Length)
        {
            if (!await _ch.Reader.WaitToReadAsync(ct))
            {
                return 0;
            }
            _ch.Reader.TryRead(out _cur!);
            _pos = 0;
        }
        var n = Math.Min(buf.Length, _cur.Length - _pos);
        _cur.AsMemory(_pos, n).CopyTo(buf);
        _pos += n;
        return n;
    }

    /// <summary>Both ends of a duplex connection, like tokio::io::duplex.</summary>
    public static (DuplexEnd A, DuplexEnd B) Duplex()
    {
        var ab = new Pipe();
        var ba = new Pipe();
        return (new DuplexEnd(ba, ab), new DuplexEnd(ab, ba));
    }
}

public sealed class DuplexEnd(Pipe read, Pipe write) : Stream
{
    public override bool CanRead => true;
    public override bool CanWrite => true;
    public override bool CanSeek => false;
    public override long Length => throw new NotSupportedException();
    public override long Position { get => throw new NotSupportedException(); set => throw new NotSupportedException(); }
    public override void Flush() { }
    public override int Read(byte[] buffer, int offset, int count) => ReadAsync(buffer.AsMemory(offset, count)).AsTask().GetAwaiter().GetResult();
    public override ValueTask<int> ReadAsync(Memory<byte> buffer, CancellationToken ct = default) => read.ReadAsync(buffer, ct);
    public override void Write(byte[] buffer, int offset, int count) => write.Write(buffer.AsSpan(offset, count));
    public override ValueTask WriteAsync(ReadOnlyMemory<byte> buffer, CancellationToken ct = default)
    {
        write.Write(buffer.Span);
        return ValueTask.CompletedTask;
    }
    public override long Seek(long offset, SeekOrigin origin) => throw new NotSupportedException();
    public override void SetLength(long value) => throw new NotSupportedException();

    /// <summary>Hangs up: the other end reads EOF.</summary>
    public void Hangup() => write.Close();

    public async Task<byte[]> ReadN(int n)
    {
        var b = new byte[n];
        await ReadExactlyAsync(b).AsTask().WaitAsync(TimeSpan.FromSeconds(10));
        return b;
    }

    public void Send(params byte[] data) => Write(data, 0, data.Length);
}

public class RfbTests
{
    private static byte[] Px(byte v) => [v, v, v, 0];

    private static Framebuffer FbFrom(int w, int h, Func<int, int, byte> f)
    {
        var fb = new Framebuffer(w, h);
        for (var y = 0; y < h; y++)
        {
            for (var x = 0; x < w; x++)
            {
                Px(f(x, y)).CopyTo(fb.Data, (y * w + x) * 4);
            }
        }
        return fb;
    }

    private static byte At(Framebuffer fb, int x, int y) => fb.Data[(y * fb.Width + x) * 4];

    [Fact]
    public void EncodesClientMessages()
    {
        Assert.Equal([0, 0, 0, 0, 32, 24, 0, 1, 0, 255, 0, 255, 0, 255, 16, 8, 0, 0, 0, 0], RfbProtocol.SetPixelFormat());
        Assert.Equal([2, 0, 0, 3, 0, 0, 0, 0, 0, 0, 0, 1, 0xff, 0xff, 0xff, 0x21], RfbProtocol.SetEncodings([0, 1, -223]));
        Assert.Equal([3, 1, 0, 1, 0, 2, 2, 128, 1, 224], RfbProtocol.UpdateRequest(true, 1, 2, 640, 480));
        Assert.Equal([4, 1, 0, 0, 0, 0, 0xff, 0x0d], RfbProtocol.Key(true, 0xff0d));
        Assert.Equal([5, 5, 1, 44, 0, 2], RfbProtocol.Pointer(5, 300, 2));
    }

    [Fact]
    public void RawRectIsClipped()
    {
        var fb = new Framebuffer(4, 3);
        var data = Enumerable.Range(1, 6).SelectMany(i => Px((byte)i)).ToArray(); // 3x2
        fb.ApplyRaw(2, 2, 3, 2, data);
        Assert.Equal(1, At(fb, 2, 2));
        Assert.Equal(2, At(fb, 3, 2));
        Assert.Equal(0, At(fb, 1, 2));
        Assert.Equal(0, At(fb, 2, 1));
        fb.ApplyRaw(0, 0, 3, 2, data);
        Assert.Equal((1, 3, 4, 6), (At(fb, 0, 0), At(fb, 2, 0), At(fb, 0, 1), At(fb, 2, 1)));
        fb.ApplyRaw(9, 9, 3, 2, data); // entirely outside: nothing, no exception
    }

    [Fact]
    public void CopyRectHandlesOverlap()
    {
        static byte F(int x, int y) => (byte)(y * 10 + x);
        // Down-right by one.
        var fb = FbFrom(5, 5, F);
        fb.CopyRect(0, 0, 1, 1, 3, 3);
        for (var y = 0; y < 3; y++)
        {
            for (var x = 0; x < 3; x++)
            {
                Assert.Equal(F(x, y), At(fb, x + 1, y + 1));
            }
        }
        Assert.Equal(F(0, 0), At(fb, 0, 0));
        // Up-left by one.
        fb = FbFrom(5, 5, F);
        fb.CopyRect(1, 1, 0, 0, 3, 3);
        for (var y = 0; y < 3; y++)
        {
            for (var x = 0; x < 3; x++)
            {
                Assert.Equal(F(x + 1, y + 1), At(fb, x, y));
            }
        }
        // Same row, shifted right (scrolling text).
        fb = FbFrom(5, 2, F);
        fb.CopyRect(0, 0, 2, 0, 3, 2);
        Assert.Equal((F(0, 0), F(1, 0), F(2, 1)), (At(fb, 2, 0), At(fb, 3, 0), At(fb, 4, 1)));
        // Out-of-range source is clipped, not an exception.
        fb = FbFrom(5, 5, F);
        fb.CopyRect(4, 4, 0, 0, 3, 3);
        Assert.Equal(F(4, 4), At(fb, 0, 0));
        Assert.Equal(F(1, 0), At(fb, 1, 0));
    }

    [Fact]
    public void MapsViewToFramebuffer()
    {
        // 800x600 screen in a 1000x600 view: scale 1, 100px bars left/right.
        Assert.Equal((100.0, 0.0, 1.0), RfbProtocol.Fit(1000, 600, 800, 600));
        Assert.Equal((0, 0), RfbProtocol.ViewToFramebuffer(100, 0, 1000, 600, 800, 600));
        Assert.Equal((0, 300), RfbProtocol.ViewToFramebuffer(50, 300, 1000, 600, 800, 600));
        Assert.Equal((799, 599), RfbProtocol.ViewToFramebuffer(999, 599, 1000, 600, 800, 600));
        Assert.Equal((799, 599), RfbProtocol.ViewToFramebuffer(5000, 5000, 1000, 600, 800, 600));
        // Half size, letterboxed top/bottom.
        Assert.Equal((0.0, 50.0, 0.5), RfbProtocol.Fit(400, 400, 800, 600));
        Assert.Equal((400, 300), RfbProtocol.ViewToFramebuffer(200, 200, 400, 400, 800, 600));
        Assert.Equal((0.0, 0.0, 1.0), RfbProtocol.Fit(0, 0, 800, 600));
    }

    [Fact]
    public void DecodesCursor()
    {
        // 9x2, mask rows padded to 2 bytes; only (0,0), (8,0) and (1,1) visible.
        var pixels = Enumerable.Repeat(new byte[] { 1, 2, 255, 0 }, 18).SelectMany(p => p).ToArray();
        var c = CursorImage.Decode(9, 2, 1, 1, pixels, [0b1000_0000, 0b1000_0000, 0b0100_0000, 0]);
        var visible = Enumerable.Range(0, 18).Where(i => c.Bgra[i * 4 + 3] == 255).ToArray();
        Assert.Equal([0, 8, 10], visible);
        Assert.Equal([1, 2, 255, 255], c.Bgra[..4]);
        Assert.False(c.IsEmpty);
        Assert.True(CursorImage.Decode(1, 1, 0, 0, new byte[4], [0]).IsEmpty);
        Assert.True(new CursorImage(0, 0, 0, 0, []).IsEmpty);
    }

    /// <summary>Fake server side of the handshake (3.8, security None).</summary>
    private static async Task ServerHandshake(DuplexEnd s, int w, int h)
    {
        s.Send("RFB 003.008\n"u8.ToArray());
        Assert.Equal("RFB 003.008\n"u8.ToArray(), await s.ReadN(12));
        s.Send(2, 2, 1); // offers VNC auth and None
        Assert.Equal([1], await s.ReadN(1));
        s.Send(0, 0, 0, 0);
        Assert.Equal([1], await s.ReadN(1)); // ClientInit shared
        var init = new List<byte> { (byte)(w >> 8), (byte)w, (byte)(h >> 8), (byte)h };
        init.AddRange([32, 24, 0, 1, 0, 255, 0, 255, 0, 255, 16, 8, 0, 0, 0, 0]);
        init.AddRange([0, 0, 0, 4]);
        init.AddRange("test"u8.ToArray());
        s.Send([.. init]);
    }

    private static byte[] RectHeader(int x, int y, int w, int h, int enc) =>
        [(byte)(x >> 8), (byte)x, (byte)(y >> 8), (byte)y, (byte)(w >> 8), (byte)w, (byte)(h >> 8), (byte)h,
         (byte)(enc >> 24), (byte)(enc >> 16), (byte)(enc >> 8), (byte)enc];

    private sealed record Copy(int Width, int Height, byte[] Data);

    [Fact]
    public async Task FullSessionAgainstFakeServer()
    {
        var (client, server) = Pipe.Duplex();
        var cmds = Channel.CreateUnbounded<byte[]>();
        var frames = new List<Copy>();
        var cursors = new List<CursorImage>();
        var session = Task.Run(() => RfbSession.RunAsync(client, cmds.Reader, cmds.Writer,
            fb => { lock (frames) frames.Add(new Copy(fb.Width, fb.Height, fb.Data.ToArray())); },
            c => { lock (cursors) cursors.Add(c); }));

        await ServerHandshake(server, 4, 2);
        Assert.Equal(RfbProtocol.SetPixelFormat(), await server.ReadN(20));
        Assert.Equal(RfbProtocol.SetEncodings([0, 1, -223, -239]), await server.ReadN(20));
        Assert.Equal(RfbProtocol.UpdateRequest(false, 0, 0, 4, 2), await server.ReadN(10));

        // Update: raw 2x1 at (0,0), then CopyRect of it to (2,1).
        var m = new List<byte> { 0, 0, 0, 2 };
        m.AddRange(RectHeader(0, 0, 2, 1, 0));
        m.AddRange([1, 2, 3, 0, 4, 5, 6, 0]);
        m.AddRange(RectHeader(2, 1, 2, 1, 1));
        m.AddRange([0, 0, 0, 0]);
        server.Send([.. m]);
        Assert.Equal(RfbProtocol.UpdateRequest(true, 0, 0, 4, 2), await server.ReadN(10));
        lock (frames)
        {
            Assert.Equal(2, frames.Count); // initial black frame + one update
            var fb = frames[1].Data;
            Assert.Equal([1, 2, 3, 0, 4, 5, 6, 0], fb[0..8]);
            Assert.Equal([1, 2, 3, 0, 4, 5, 6, 0], fb[24..32]);
            Assert.Equal(new byte[16], fb[8..24]);
        }

        // Noise the client must consume: colour map, bell, cut text; then a desktop resize.
        m = [1, 0, 0, 0, 0, 2, .. new byte[12], 2, 3, 0, 0, 0, 0, 0, 0, 5, .. "hello"u8.ToArray(), 0, 0, 0, 1, .. RectHeader(0, 0, 3, 3, -223)];
        server.Send([.. m]);
        Assert.Equal(RfbProtocol.UpdateRequest(false, 0, 0, 3, 3), await server.ReadN(10));
        lock (frames)
        {
            Assert.Equal(3, frames.Count);
            Assert.Equal((3, 3, 36), (frames[2].Width, frames[2].Height, frames[2].Data.Length));
        }

        // A 9x2 pointer with its hotspot at (1,1).
        m = [0, 0, 0, 1, .. RectHeader(1, 1, 9, 2, -239)];
        for (var i = 0; i < 18; i++)
        {
            m.AddRange([0, 0, 255, 0]);
        }
        m.AddRange([0b1000_0000, 0b1000_0000, 0b0100_0000, 0]);
        server.Send([.. m]);
        Assert.Equal(RfbProtocol.UpdateRequest(true, 0, 0, 3, 3), await server.ReadN(10));
        lock (cursors)
        {
            var c = Assert.Single(cursors);
            Assert.Equal((9, 2, 1, 1), (c.Width, c.Height, c.HotX, c.HotY));
            Assert.Equal([0, 0, 255, 255], c.Bgra[..4]);
        }

        // Input travels through the command channel.
        cmds.Writer.TryWrite(RfbProtocol.Key(true, 0xff52));
        Assert.Equal(RfbProtocol.Key(true, 0xff52), await server.ReadN(8));

        // Server hangs up between messages: a normal close.
        server.Hangup();
        await session.WaitAsync(TimeSpan.FromSeconds(10));
    }

    [Fact]
    public async Task LargeRawRectanglesArriveInPieces()
    {
        var (client, server) = Pipe.Duplex();
        var cmds = Channel.CreateUnbounded<byte[]>();
        var last = Array.Empty<byte>();
        var session = Task.Run(() => RfbSession.RunAsync(client, cmds.Reader, cmds.Writer, fb => last = fb.Data.ToArray(), _ => { }));
        await ServerHandshake(server, 300, 300);
        await server.ReadN(50);
        // 300x300 raw = 360000 bytes: more than the reader's buffer, sent in odd-sized chunks.
        var pixels = new byte[300 * 300 * 4];
        new Random(1).NextBytes(pixels);
        var msg = new byte[] { 0, 0, 0, 1 }.Concat(RectHeader(0, 0, 300, 300, 0)).Concat(pixels).ToArray();
        for (var i = 0; i < msg.Length; i += 7777)
        {
            server.Send(msg[i..Math.Min(msg.Length, i + 7777)]);
        }
        await server.ReadN(10);
        Assert.Equal(pixels, last);
        cmds.Writer.Complete();
        await session.WaitAsync(TimeSpan.FromSeconds(10));
    }

    [Fact]
    public async Task LocalDisconnectEndsSession()
    {
        var (client, server) = Pipe.Duplex();
        var cmds = Channel.CreateUnbounded<byte[]>();
        var session = Task.Run(() => RfbSession.RunAsync(client, cmds.Reader, cmds.Writer, _ => { }, _ => { }));
        await ServerHandshake(server, 2, 2);
        await server.ReadN(50);
        cmds.Writer.Complete();
        await session.WaitAsync(TimeSpan.FromSeconds(10));
    }

    [Fact]
    public async Task LocalDisconnectDuringHandshake()
    {
        var (client, _) = Pipe.Duplex();
        var cmds = Channel.CreateUnbounded<byte[]>();
        var session = Task.Run(() => RfbSession.RunAsync(client, cmds.Reader, cmds.Writer, _ => { }, _ => { }));
        await Task.Delay(50);
        cmds.Writer.Complete();
        await session.WaitAsync(TimeSpan.FromSeconds(10));
    }

    [Fact]
    public async Task Handshake33AndFailures()
    {
        // 3.3: server picks the security type.
        var (client, server) = Pipe.Duplex();
        var srv = Task.Run(async () =>
        {
            server.Send("RFB 003.003\n"u8.ToArray());
            Assert.Equal("RFB 003.003\n"u8.ToArray(), await server.ReadN(12));
            server.Send(0, 0, 0, 1);
            Assert.Equal([1], await server.ReadN(1));
            server.Send(0, 10, 0, 5);
            server.Send(new byte[16]);
            server.Send(0, 0, 0, 0);
        });
        Assert.Equal(new ServerInit(10, 5, ""), await RfbProtocol.HandshakeAsync(client));
        await srv;

        // 3.8 with only VNC auth: a clear error.
        (client, server) = Pipe.Duplex();
        server.Send("RFB 003.008\n"u8.ToArray());
        server.Send(1, 2);
        var e = await Assert.ThrowsAsync<RfbException>(() => RfbProtocol.HandshakeAsync(client));
        Assert.Contains("no supported security type", e.Message);

        // Refusal with a reason.
        (client, server) = Pipe.Duplex();
        server.Send("RFB 003.008\n"u8.ToArray());
        server.Send(0, 0, 0, 0, 4);
        server.Send("busy"u8.ToArray());
        e = await Assert.ThrowsAsync<RfbException>(() => RfbProtocol.HandshakeAsync(client));
        Assert.Contains("busy", e.Message);

        // 3.8, None offered, but the security result says no.
        (client, server) = Pipe.Duplex();
        server.Send("RFB 003.008\n"u8.ToArray());
        server.Send(1, 1, 0, 0, 0, 1, 0, 0, 0, 3);
        server.Send("bad"u8.ToArray());
        e = await Assert.ThrowsAsync<RfbException>(() => RfbProtocol.HandshakeAsync(client));
        Assert.Contains("security handshake failed: bad", e.Message);

        // Not VNC at all.
        (client, server) = Pipe.Duplex();
        server.Send("HTTP/1.1 400"u8.ToArray());
        e = await Assert.ThrowsAsync<RfbException>(() => RfbProtocol.HandshakeAsync(client));
        Assert.Contains("not a VNC server", e.Message);

        // Closed before anything.
        (client, server) = Pipe.Duplex();
        server.Hangup();
        e = await Assert.ThrowsAsync<RfbException>(() => RfbProtocol.HandshakeAsync(client));
        Assert.Contains("closed before it started", e.Message);
    }

    [Fact]
    public async Task UnsupportedEncodingIsAnError()
    {
        var (client, server) = Pipe.Duplex();
        var cmds = Channel.CreateUnbounded<byte[]>();
        var session = Task.Run(() => RfbSession.RunAsync(client, cmds.Reader, cmds.Writer, _ => { }, _ => { }));
        await ServerHandshake(server, 2, 2);
        await server.ReadN(50);
        server.Send([0, 0, 0, 1, .. RectHeader(0, 0, 1, 1, 16)]); // ZRLE
        var e = await Assert.ThrowsAsync<RfbException>(() => session.WaitAsync(TimeSpan.FromSeconds(10)));
        Assert.Contains("unsupported encoding 16", e.Message);
    }

    [Fact]
    public async Task HangupMidMessageIsAnError()
    {
        var (client, server) = Pipe.Duplex();
        var cmds = Channel.CreateUnbounded<byte[]>();
        var session = Task.Run(() => RfbSession.RunAsync(client, cmds.Reader, cmds.Writer, _ => { }, _ => { }));
        await ServerHandshake(server, 2, 2);
        await server.ReadN(50);
        server.Send([0, 0, 0, 1, .. RectHeader(0, 0, 2, 2, 0), 1, 2, 3]);
        server.Hangup();
        var e = await Assert.ThrowsAsync<RfbException>(() => session.WaitAsync(TimeSpan.FromSeconds(10)));
        Assert.Contains("ended in the middle of a message", e.Message);
    }

    [Fact]
    public void FrameSlotCoalescesAndReusesBuffers()
    {
        var slot = new FrameSlot();
        var fb = new Framebuffer(2, 1);
        fb.Data[0] = 1;
        Assert.True(slot.Put(fb)); // UI must be told
        fb.Data[0] = 2;
        Assert.False(slot.Put(fb)); // already told: only the newest is kept
        var f = slot.Take();
        Assert.NotNull(f);
        Assert.Equal(2, f.Data[0]);
        Assert.Null(slot.Take());
        slot.Recycle(f);
        fb.Data[0] = 3;
        Assert.True(slot.Put(fb));
        var g = slot.Take()!;
        Assert.Same(f.Data, g.Data); // reused
        Assert.Equal(3, g.Data[0]);
        fb.Resize(4, 4);
        slot.Recycle(g);
        Assert.True(slot.Put(fb));
        var h = slot.Take()!;
        Assert.Equal((4, 4, 16), (h.Width, h.Height, h.Stride));
        Assert.True(h.Data.Length >= 64);
    }
}

public class RfbInputTests
{
    [Fact]
    public void ReleasesMatchPresses()
    {
        var i = new RfbInput();
        Assert.Equal(RfbProtocol.Key(true, 'a'), i.Key(0x41, 'a', true));
        // Released while the keysym would be different now: the pressed one is released.
        Assert.Equal(RfbProtocol.Key(false, 'a'), i.Key(0x41, 'A', false));
        // A release we never saw pressed: sent as is.
        Assert.Equal(RfbProtocol.Key(false, 0xff0d), i.Key(0x0d, 0xff0d, false));
        Assert.Null(i.Key(0xff, 0, true));
    }

    [Fact]
    public void ButtonsAndPointer()
    {
        var i = new RfbInput();
        Assert.Equal(RfbProtocol.Pointer(0, 10, 20), i.MoveTo(10, 20));
        Assert.Equal(RfbProtocol.Pointer(1, 11, 20), i.Button(1, true, 11, 20));
        Assert.Equal(RfbProtocol.Pointer(5, 11, 20), i.Button(3, true, 11, 20));
        Assert.Equal(RfbProtocol.Pointer(4, 12, 21), i.Button(1, false, 12, 21));
        Assert.Null(i.Button(8, true, 0, 0));
        Assert.Equal(4, i.ButtonMask);
    }

    [Fact]
    public void WheelClicksAddUp()
    {
        var i = new RfbInput();
        i.MoveTo(5, 6);
        Assert.Empty(i.Scroll(0, 0.5));
        var down = i.Scroll(0, 0.5);
        Assert.Equal([RfbProtocol.Pointer(16, 5, 6), RfbProtocol.Pointer(0, 5, 6)], down);
        var up = i.Scroll(0, -2);
        Assert.Equal(4, up.Count);
        Assert.Equal(RfbProtocol.Pointer(8, 5, 6), up[0]);
        Assert.Equal(RfbProtocol.Pointer(64, 5, 6), i.Scroll(1, 0)[0]);
    }

    [Fact]
    public void ReleaseAllOnFocusLoss()
    {
        var i = new RfbInput();
        i.Key(0xa2, 0xffe3, true);
        i.Key(0x41, 'a', true);
        i.Button(1, true, 3, 4);
        var msgs = i.ReleaseAll();
        Assert.Equal([RfbProtocol.Key(false, 0xffe3), RfbProtocol.Key(false, 'a'), RfbProtocol.Pointer(0, 3, 4)], msgs);
        Assert.Empty(i.ReleaseAll());
    }

    [Fact]
    public void CtrlAltDel()
    {
        var m = RfbInput.CtrlAltDel();
        Assert.Equal(6, m.Count);
        Assert.Equal(RfbProtocol.Key(true, 0xffe3), m[0]);
        Assert.Equal(RfbProtocol.Key(true, 0xffff), m[2]);
        Assert.Equal(RfbProtocol.Key(false, 0xffe9), m[4]);
    }
}

public class KeysymTests
{
    [Theory]
    [InlineData(0x41, false, null, 0x61u)] // A → a
    [InlineData(0x5A, false, null, 0x7au)] // Z → z
    [InlineData(0x30, false, null, 0x30u)] // 0
    [InlineData(0x39, false, null, 0x39u)] // 9
    [InlineData(0x0D, false, null, 0xff0du)] // Return
    [InlineData(0x0D, true, null, 0xff8du)] // KP_Enter
    [InlineData(0x09, false, null, 0xff09u)] // Tab
    [InlineData(0x1B, false, null, 0xff1bu)] // Escape
    [InlineData(0x08, false, null, 0xff08u)] // BackSpace
    [InlineData(0x20, false, null, 0x20u)] // space
    [InlineData(0x25, false, null, 0xff51u)] // Left
    [InlineData(0x26, false, null, 0xff52u)] // Up
    [InlineData(0x27, false, null, 0xff53u)] // Right
    [InlineData(0x28, false, null, 0xff54u)] // Down
    [InlineData(0x24, false, null, 0xff50u)] // Home
    [InlineData(0x23, false, null, 0xff57u)] // End
    [InlineData(0x21, false, null, 0xff55u)] // Page_Up
    [InlineData(0x22, false, null, 0xff56u)] // Page_Down
    [InlineData(0x2D, false, null, 0xff63u)] // Insert
    [InlineData(0x2E, false, null, 0xffffu)] // Delete
    [InlineData(0x70, false, null, 0xffbeu)] // F1
    [InlineData(0x7B, false, null, 0xffc9u)] // F12
    [InlineData(0xA0, false, null, 0xffe1u)] // Shift_L
    [InlineData(0xA1, false, null, 0xffe2u)] // Shift_R
    [InlineData(0xA2, false, null, 0xffe3u)] // Control_L
    [InlineData(0xA3, false, null, 0xffe4u)] // Control_R
    [InlineData(0xA4, false, null, 0xffe9u)] // Alt_L
    [InlineData(0xA5, false, null, 0xffeau)] // Alt_R
    [InlineData(0x11, true, null, 0xffe4u)] // generic Ctrl, extended → right
    [InlineData(0x12, false, null, 0xffe9u)] // generic Alt → left
    [InlineData(0x10, false, null, 0xffe1u)] // generic Shift
    [InlineData(0x5B, false, null, 0xffebu)] // Super_L
    [InlineData(0x5C, false, null, 0xffecu)] // Super_R
    [InlineData(0x14, false, null, 0xffe5u)] // Caps_Lock
    [InlineData(0x60, false, null, 0xffb0u)] // KP_0
    [InlineData(0x69, false, null, 0xffb9u)] // KP_9
    [InlineData(0x6A, false, null, 0xffaau)] // KP_Multiply
    [InlineData(0x6B, false, null, 0xffabu)] // KP_Add
    [InlineData(0x6D, false, null, 0xffadu)] // KP_Subtract
    [InlineData(0x6E, false, null, 0xffaeu)] // KP_Decimal
    [InlineData(0x6F, false, null, 0xffafu)] // KP_Divide
    [InlineData(0x90, false, null, 0xff7fu)] // Num_Lock
    [InlineData(0xBA, false, ';', 0x3bu)] // OEM_1 in US layout
    [InlineData(0xBF, false, '/', 0x2fu)]
    [InlineData(0xDE, false, 'Ä', 0xe4u)] // Latin-1, lowercased
    [InlineData(0xDB, false, 'Ğ', 0x0100011fu)] // beyond Latin-1: Unicode keysym
    [InlineData(0xFF, false, null, 0u)] // nothing
    public void MapsVirtualKeys(int vk, bool extended, char? ch, uint keysym) =>
        Assert.Equal(keysym, Keysyms.FromVirtualKey(vk, extended, ch));
}

public class CursorFileTests
{
    [Fact]
    public void BuildsAWindowsCursor()
    {
        // 2x2: top row red/transparent, bottom row green/blue; hotspot (1,0).
        byte[] bgra = [0, 0, 255, 255, 0, 0, 0, 0, 0, 255, 0, 255, 255, 0, 0, 255];
        var f = CursorFile.Build(new CursorImage(2, 2, 1, 0, bgra));
        Assert.Equal(6 + 16 + 40 + 16 + 8, f.Length);
        Assert.Equal([0, 0, 2, 0, 1, 0], f[..6]); // a cursor, one image
        Assert.Equal((2, 2), (f[6], f[7]));
        Assert.Equal((1, 0), (BitConverter.ToUInt16(f, 10), BitConverter.ToUInt16(f, 12))); // hotspot
        Assert.Equal(40 + 16 + 8, BitConverter.ToInt32(f, 14));
        Assert.Equal(22, BitConverter.ToInt32(f, 18));
        Assert.Equal((40, 2, 4, 32), (BitConverter.ToInt32(f, 22), BitConverter.ToInt32(f, 26), BitConverter.ToInt32(f, 30), (int)BitConverter.ToUInt16(f, 36)));
        // Bottom-up: the first stored row is the guest's bottom row.
        Assert.Equal(bgra[8..16], f[62..70]);
        Assert.Equal(bgra[0..8], f[70..78]);
        Assert.Equal(new byte[8], f[78..86]); // AND mask
    }

    [Fact]
    public void HugeCursorsAreCropped()
    {
        var f = CursorFile.Build(new CursorImage(300, 1, 299, 0, new byte[300 * 4]));
        Assert.Equal(0, f[6]); // 256
        Assert.Equal(255, BitConverter.ToUInt16(f, 10));
    }
}
