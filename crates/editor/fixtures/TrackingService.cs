using PostHog;
using System.Threading.Tasks;
using VendorSmart.Core.Common.TrackingService;
using VendorSmart.Core.Common.TrackingService.TrackingEvents;

namespace VendorCoreApi.Services;

public class TrackingService(IPostHogClient client) : ITrackingService
{
    private readonly IPostHogClient _client = client;
    public async Task TrackBusinessEvent(VendorMostExpensivePlanChanged @event)
    {
        await _client.GroupIdentifyAsync(nameof(PostHogGroupType.Vendor), @event.VendorUuid.ToString(), @event.VendorNickName, properties: new() {
            ["planName"] = @event.PlanName
        });
    }
}
