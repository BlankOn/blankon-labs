using System.Globalization;
using System.Net;
using System.Net.Sockets;

namespace BlankOnLabs.Core.Connection;

/// <summary>"192.168.1.5:7445", "t14gen2.local:7445" or "[fe80::1]:7445".</summary>
public readonly record struct HostPort(string Host, int Port)
{
    public static bool TryParse(string text, int defaultPort, out HostPort result)
    {
        result = default;
        var s = text.Trim();
        if (s.Length == 0 || s.Contains(' ') || s.Contains('/'))
        {
            return false;
        }
        string host;
        string? port = null;
        if (s.StartsWith('['))
        {
            var close = s.IndexOf(']');
            if (close < 0)
            {
                return false;
            }
            host = s[1..close];
            var after = s[(close + 1)..];
            if (after.Length > 0)
            {
                if (!after.StartsWith(':'))
                {
                    return false;
                }
                port = after[1..];
            }
            if (!IPAddress.TryParse(host, out var v6) || v6.AddressFamily != AddressFamily.InterNetworkV6)
            {
                return false;
            }
        }
        else
        {
            var colons = s.Count(c => c == ':');
            if (colons > 1)
            {
                // A bare IPv6 address, no port.
                if (!IPAddress.TryParse(s, out var v6) || v6.AddressFamily != AddressFamily.InterNetworkV6)
                {
                    return false;
                }
                host = s;
            }
            else if (colons == 1)
            {
                var i = s.IndexOf(':');
                host = s[..i];
                port = s[(i + 1)..];
            }
            else
            {
                host = s;
            }
        }
        if (host.Length == 0)
        {
            return false;
        }
        var p = defaultPort;
        if (port is not null && (!int.TryParse(port, NumberStyles.None, CultureInfo.InvariantCulture, out p) || p is < 1 or > 65535))
        {
            return false;
        }
        result = new HostPort(host, p);
        return true;
    }

    public static HostPort Parse(string text, int defaultPort) =>
        TryParse(text, defaultPort, out var r) ? r : throw new FormatException($"invalid address “{text}”");

    public override string ToString() =>
        Host.Contains(':') ? $"[{Host}]:{Port.ToString(CultureInfo.InvariantCulture)}" : $"{Host}:{Port.ToString(CultureInfo.InvariantCulture)}";
}
