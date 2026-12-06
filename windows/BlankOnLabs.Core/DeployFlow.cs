using Blankonlabs.V1;

namespace BlankOnLabs.Core;

/// <summary>
/// One button does it all (crates/gui/src/deploy.rs,
/// <c>prepare_and_deploy</c>): shut the VM down if needed and wait, check
/// its disk, then the master saves it as the next version and sends it.
/// </summary>
public static class DeployFlow
{
    /// <summary>
    /// Runs the deploy. <paramref name="status"/> gets "Shutting down image-1…"
    /// and the like. Throws <see cref="MasterException"/> with what went wrong
    /// (show it with <see cref="Texts.ExplainDeployFailure"/>).
    /// </summary>
    public static async Task<DeployInfo> PrepareAndDeployAsync(
        MasterClient c,
        DeployRequest req,
        IProgress<string>? status,
        CancellationToken ct = default,
        TimeSpan? poll = null,
        int maxPolls = 180)
    {
        var vm = req.Vm;
        // An older master can't deploy: find out before shutting anything down.
        await c.DeploysAsync(ct).ConfigureAwait(false);

        async Task<VmState> State() =>
            (await c.VmsAsync(ct).ConfigureAwait(false)).FirstOrDefault(v => v.Name == vm)?.State ?? VmState.Off;

        if (await State().ConfigureAwait(false) != VmState.Off)
        {
            status?.Report($"Shutting down {vm}…");
            await c.VmActionAsync(vm, VmActionRequest.Types.Action.Shutdown, ct).ConfigureAwait(false);
            var off = false;
            for (var i = 0; i < maxPolls; i++)
            {
                await Task.Delay(poll ?? TimeSpan.FromSeconds(1), ct).ConfigureAwait(false);
                if (await State().ConfigureAwait(false) == VmState.Off)
                {
                    off = true;
                    break;
                }
            }
            if (!off)
            {
                throw new MasterException($"{vm} didn’t shut down by itself. Shut it down from its screen (or force it off), then deploy again.");
            }
        }
        status?.Report($"Checking {vm}’s disk…");
        var check = await c.CheckDeployAsync(vm, ct).ConfigureAwait(false);
        if (!check.Ok)
        {
            throw new MasterException(check.Problem);
        }
        status?.Report($"Starting to save {vm}…");
        return await c.DeployAsync(req, ct).ConfigureAwait(false);
    }
}
