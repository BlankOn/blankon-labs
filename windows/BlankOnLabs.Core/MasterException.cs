using System.Net.Http;
using System.Net.Sockets;
using System.Security.Authentication;
using Grpc.Core;

namespace BlankOnLabs.Core;

/// <summary>A failed request; the message is for people (shown as is).</summary>
public sealed class MasterException : Exception
{
    public MasterException(string message, StatusCode code = StatusCode.Unknown, Exception? inner = null)
        : base(message, inner)
    {
        Code = code;
    }

    /// <summary>The gRPC status code, or Unknown when it didn't come from gRPC.</summary>
    public StatusCode Code { get; }

    /// <summary>Whether the master couldn't be reached at all (rather than refusing).</summary>
    public bool IsConnectionProblem => Code is StatusCode.Unavailable or StatusCode.DeadlineExceeded;

    /// <summary>
    /// The master's message, or, when it gave none, what the code means
    /// (crates/client/src/lib.rs, <c>status</c>). Connection failures say
    /// what went wrong underneath; <paramref name="certificateProblem"/> is
    /// why our TLS check refused the master, if it did.
    /// </summary>
    public static MasterException From(RpcException e, string? address = null, string? certificateProblem = null)
    {
        var s = e.Status;
        if (certificateProblem is not null || IsTransport(s.DebugException))
        {
            var where = address is null ? "" : $" at {address}";
            var why = certificateProblem ?? Describe(s.DebugException!);
            return new MasterException($"Can’t connect to the master{where}: {why}", StatusCode.Unavailable, e);
        }
        if (!string.IsNullOrWhiteSpace(s.Detail) && s.StatusCode != StatusCode.Unimplemented)
        {
            return new MasterException(s.Detail, s.StatusCode, e);
        }
        var text = s.StatusCode switch
        {
            StatusCode.Unimplemented => "The master is older than this program and can’t do this yet. Update BlankOn Labs on the master (sudo make install).",
            StatusCode.Unavailable => "The master isn’t answering. Is blankonlabs-masterd running?",
            StatusCode.PermissionDenied or StatusCode.Unauthenticated => "Your account isn’t allowed to manage the labs.",
            StatusCode.DeadlineExceeded => "The master took too long to answer.",
            StatusCode.Cancelled => "Cancelled.",
            var c => $"The master refused ({c}) without saying why.",
        };
        return new MasterException(text, s.StatusCode, e);
    }

    /// <summary>Whether the call failed below gRPC (TCP, TLS, HTTP/2), i.e. the master wasn't reached properly.</summary>
    private static bool IsTransport(Exception? e)
    {
        for (var x = e; x is not null; x = x.InnerException)
        {
            if (x is HttpRequestException or SocketException or AuthenticationException or IOException)
            {
                return true;
            }
        }
        return false;
    }

    /// <summary>The innermost useful message of a connection failure, in plain words where we can.</summary>
    public static string Describe(Exception e)
    {
        for (var x = e; x is not null; x = x.InnerException)
        {
            switch (x)
            {
                case SocketException se:
                    return se.SocketErrorCode switch
                    {
                        SocketError.ConnectionRefused => "nothing is listening there (is blankonlabs-masterd running, with remote access turned on?)",
                        SocketError.HostNotFound or SocketError.NoData or SocketError.TryAgain => "that name isn’t known on this network",
                        SocketError.TimedOut => "no answer (wrong address, or a firewall in the way)",
                        SocketError.HostUnreachable or SocketError.NetworkUnreachable => "that address can’t be reached from here",
                        SocketError.ConnectionReset => "the master closed the connection (it may not accept this connection file)",
                        _ => se.Message,
                    };
                case AuthenticationException ae:
                    // TLS refused: the inner exception (if any) says more.
                    if (ae.InnerException is null)
                    {
                        return $"the secure connection failed ({ae.Message}). The master may not accept this connection file any more.";
                    }
                    break;
                case TimeoutException or TaskCanceledException:
                    return "no answer in time (wrong address, or a firewall in the way)";
            }
            if (x.InnerException is null)
            {
                return x.Message;
            }
        }
        return e.Message;
    }
}
