using System.Runtime.CompilerServices;
using System.Security.Cryptography.X509Certificates;
using BlankOnLabs.Core.Connection;
using Blankonlabs.V1;
using Grpc.Core;
using Grpc.Net.Client;

namespace BlankOnLabs.Core;

/// <summary>
/// The master's <c>Admin</c> service over TCP+TLS with the teacher's
/// certificate. Every method throws <see cref="MasterException"/> with a
/// message for people.
/// </summary>
public sealed class MasterClient : IDisposable
{
    private static readonly TimeSpan ListDeadline = TimeSpan.FromSeconds(20);

    private readonly GrpcChannel _channel;
    private readonly Admin.AdminClient _admin;
    private readonly X509Certificate2[] _owned;
    private string? _certificateProblem;

    private MasterClient(GrpcChannel channel, string address, X509Certificate2[] owned)
    {
        _channel = channel;
        _admin = new Admin.AdminClient(channel);
        Address = address;
        _owned = owned;
    }

    /// <summary>For tests: any channel (e.g. to an in-process server).</summary>
    internal MasterClient(GrpcChannel channel, string address) : this(channel, address, [])
    {
    }

    /// <summary>"192.168.18.240:7445": where this client connects.</summary>
    public string Address { get; }

    /// <summary>A client for the master at <paramref name="address"/>; nothing is sent until the first call.</summary>
    public static MasterClient Create(ConnectionFile file, HostPort address, TimeSpan? connectTimeout = null)
    {
        var ca = file.LoadCa();
        var cert = file.LoadClientCertificate();
        MasterClient? client = null;
        var handler = MasterTls.CreateHandler(address, ca, cert, p => client!._certificateProblem = p, connectTimeout);
        // The URI's host is only used for TLS (SNI) and the :authority
        // header; the handler connects to `address`.
        var channel = GrpcChannel.ForAddress($"https://{MasterTls.ServerName}:{address.Port}", new GrpcChannelOptions
        {
            HttpHandler = handler,
            DisposeHttpClient = true,
            MaxReceiveMessageSize = 64 * 1024 * 1024,
            MaxSendMessageSize = 16 * 1024 * 1024,
        });
        client = new MasterClient(channel, address.ToString(), [ca, cert]);
        return client;
    }

    private MasterException Fail(RpcException e)
    {
        // Our TLS check's reason, if this failure is the handshake it refused.
        var problem = e.Status.DebugException is not null ? Interlocked.Exchange(ref _certificateProblem, null) : null;
        return MasterException.From(e, Address, problem);
    }

    private static CallOptions List(CancellationToken ct) => new(deadline: DateTime.UtcNow + ListDeadline, cancellationToken: ct);
    private static CallOptions Act(CancellationToken ct) => new(cancellationToken: ct);

    private async Task<T> Call<T>(Func<AsyncUnaryCall<T>> call)
    {
        try
        {
            return await call().ResponseAsync.ConfigureAwait(false);
        }
        catch (RpcException e)
        {
            throw Fail(e);
        }
    }

    /// <summary>Who the master thinks we are ("teacher budi") and its name; the connection check.</summary>
    public Task<WhoAmIReply> WhoAmIAsync(CancellationToken ct = default) =>
        Call(() => _admin.WhoAmIAsync(new Empty(), List(ct)));

    // ----------------------------------------------------------- computers

    public async Task<IReadOnlyList<NodeInfo>> NodesAsync(CancellationToken ct = default) =>
        (await Call(() => _admin.ListNodesAsync(new Empty(), List(ct))).ConfigureAwait(false)).Nodes;

    public Task RemoveNodeAsync(string name, CancellationToken ct = default) =>
        Call(() => _admin.RemoveNodeAsync(new NodeName { Name = name }, Act(ct)));

    /// <summary>Renames a node and/or moves it; empty strings keep the current value.</summary>
    public Task<NodeInfo> UpdateNodeAsync(string name, string newName, string room, CancellationToken ct = default) =>
        Call(() => _admin.UpdateNodeAsync(new UpdateNodeRequest { Name = name, NewName = newName, Room = room }, Act(ct)));

    /// <summary>Starts adding computers to <paramref name="room"/> (replacing a running PIN).</summary>
    public Task<PinInfo> StartPinAsync(string room, uint minutes = 60, CancellationToken ct = default) =>
        Call(() => _admin.StartPinAsync(new PinRequest { Room = room, Minutes = minutes }, Act(ct)));

    /// <summary>The running PIN, or null.</summary>
    public async Task<PinInfo?> PinAsync(CancellationToken ct = default)
    {
        var p = await Call(() => _admin.GetPinAsync(new Empty(), List(ct))).ConfigureAwait(false);
        return string.IsNullOrEmpty(p.Pin) ? null : p;
    }

    public Task StopPinAsync(CancellationToken ct = default) =>
        Call(() => _admin.StopPinAsync(new Empty(), Act(ct)));

    public async Task<IReadOnlyList<JobInfo>> JobsAsync(CancellationToken ct = default) =>
        (await Call(() => _admin.ListJobsAsync(new Empty(), List(ct))).ConfigureAwait(false)).Jobs;

    /// <summary>Sends a job to the named nodes and/or every node in a room.</summary>
    public async Task<IReadOnlyList<JobInfo>> SubmitAsync(IEnumerable<string> nodes, string? room, Job job, CancellationToken ct = default)
    {
        var req = new SubmitJobRequest { Room = room ?? "", Job = job };
        req.Nodes.AddRange(nodes);
        return (await Call(() => _admin.SubmitJobAsync(req, Act(ct))).ConfigureAwait(false)).Jobs;
    }

    public Task<IReadOnlyList<JobInfo>> SubmitAsync(Scope scope, Job job, CancellationToken ct = default) =>
        scope.IsRoom ? SubmitAsync([], scope.Name, job, ct) : SubmitAsync([scope.Name], null, job, ct);

    // -------------------------------------------------------------- deploys

    public Task<DeployInfo> DeployAsync(DeployRequest req, CancellationToken ct = default) =>
        Call(() => _admin.DeployAsync(req, Act(ct)));

    /// <summary>Newest first.</summary>
    public async Task<IReadOnlyList<DeployInfo>> DeploysAsync(CancellationToken ct = default) =>
        (await Call(() => _admin.ListDeploysAsync(new Empty(), List(ct))).ConfigureAwait(false)).Deploys;

    public Task<DeployCheck> CheckDeployAsync(string vm, CancellationToken ct = default) =>
        Call(() => _admin.CheckDeployAsync(new VmName { Name = vm }, Act(ct)));

    public async Task<IReadOnlyList<JobInfo>> GoBackAsync(string room, CancellationToken ct = default) =>
        (await Call(() => _admin.GoBackAsync(new GoBackRequest { Room = room }, Act(ct))).ConfigureAwait(false)).Jobs;

    // ------------------------------------------------------------------ VMs

    public async Task<IReadOnlyList<VmInfo>> VmsAsync(CancellationToken ct = default) =>
        (await Call(() => _admin.ListVmsAsync(new Empty(), List(ct))).ConfigureAwait(false)).Vms;

    /// <summary>Can take minutes when it copies a disk image: no deadline.</summary>
    public Task<VmInfo> CreateVmAsync(CreateVmRequest req, CancellationToken ct = default) =>
        Call(() => _admin.CreateVmAsync(req, Act(ct)));

    public Task VmActionAsync(string name, VmActionRequest.Types.Action action, CancellationToken ct = default) =>
        Call(() => _admin.VmActionAsync(new VmActionRequest { Name = name, Action = action }, Act(ct)));

    /// <summary>Attaches an install medium (a path on the master; empty: ejects); used at next start.</summary>
    public Task SetVmIsoAsync(string name, string iso, CancellationToken ct = default) =>
        Call(() => _admin.SetVmIsoAsync(new SetVmIsoRequest { Name = name, Iso = iso }, Act(ct)));

    public Task<SnapshotInfo> TakeSnapshotAsync(string vm, string label, CancellationToken ct = default) =>
        Call(() => _admin.TakeSnapshotAsync(new TakeSnapshotRequest { Vm = vm, Label = label }, Act(ct)));

    public Task RestoreSnapshotAsync(string vm, string id, CancellationToken ct = default) =>
        Call(() => _admin.RestoreSnapshotAsync(new SnapshotRef { Vm = vm, Id = id }, Act(ct)));

    public Task DeleteSnapshotAsync(string vm, string id, CancellationToken ct = default) =>
        Call(() => _admin.DeleteSnapshotAsync(new SnapshotRef { Vm = vm, Id = id }, Act(ct)));

    /// <summary>
    /// The VM's screen as a VNC byte stream. The first message names the VM;
    /// a VM that isn't running fails here (the master answers at once).
    /// Dispose the stream to end the call.
    /// </summary>
    public async Task<Stream> VmDisplayAsync(string vm, CancellationToken ct = default)
    {
        var call = _admin.VmDisplay(new CallOptions(cancellationToken: ct));
        Task<bool> first;
        try
        {
            await call.RequestStream.WriteAsync(new DisplayData { Vm = vm }, ct).ConfigureAwait(false);
            await call.ResponseHeadersAsync.ConfigureAwait(false);
            // A refusal (e.g. the VM isn't running) ends the call right away;
            // a VNC server speaks first. So wait a moment for the first
            // message: an error then surfaces here, not as a broken stream.
            first = call.ResponseStream.MoveNext(ct);
            if (await Task.WhenAny(first, Task.Delay(TimeSpan.FromSeconds(3), ct)).ConfigureAwait(false) == first)
            {
                await first.ConfigureAwait(false);
            }
        }
        catch (RpcException e)
        {
            call.Dispose();
            throw Fail(e);
        }
        catch
        {
            call.Dispose();
            throw;
        }
        return new GrpcDuplexStream(call.ResponseStream, call.RequestStream, call, first);
    }

    // --------------------------------------------------------------- watch

    /// <summary>
    /// Change notifications, until the master goes away (the sequence ends)
    /// or the connection breaks (throws).
    /// </summary>
    public async IAsyncEnumerable<Event.Types.Kind> WatchAsync([EnumeratorCancellation] CancellationToken ct = default)
    {
        using var call = _admin.Watch(new Empty(), new CallOptions(cancellationToken: ct));
        while (true)
        {
            bool more;
            try
            {
                more = await call.ResponseStream.MoveNext(ct).ConfigureAwait(false);
            }
            catch (RpcException e) when (e.StatusCode == StatusCode.Cancelled && ct.IsCancellationRequested)
            {
                throw new OperationCanceledException(ct);
            }
            catch (RpcException e)
            {
                throw Fail(e);
            }
            if (!more)
            {
                yield break;
            }
            yield return call.ResponseStream.Current.Kind;
        }
    }

    // ------------------------------------------------------------ all of it

    /// <summary>
    /// Everything the app shows. A master without VM support (or an older
    /// one) still works: VMs and deploys are then empty.
    /// </summary>
    public async Task<LabData> LoadAsync(CancellationToken ct = default)
    {
        var nodes = NodesAsync(ct);
        var pin = PinAsync(ct);
        var jobs = JobsAsync(ct);
        var vms = Tolerant(VmsAsync(ct));
        var deploys = Tolerant(DeploysAsync(ct));
        await Task.WhenAll(nodes, pin, jobs, vms, deploys).ConfigureAwait(false);
        return new LabData(await nodes, await pin, await jobs, await vms, await deploys);
    }

    private static async Task<IReadOnlyList<T>> Tolerant<T>(Task<IReadOnlyList<T>> t)
    {
        try
        {
            return await t.ConfigureAwait(false);
        }
        catch (MasterException e) when (!e.IsConnectionProblem)
        {
            return [];
        }
    }

    public void Dispose()
    {
        _channel.Dispose();
        foreach (var c in _owned)
        {
            c.Dispose();
        }
    }
}
