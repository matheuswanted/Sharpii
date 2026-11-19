using Microsoft.AspNetCore.Authorization;
using Microsoft.AspNetCore.Mvc;
using VendorSmart.Core.Vendors.UseCases.VendorSearch;
using static VendorSmart.Core.Common.AuthorizationPolicies;

namespace VendorSmart.Core.Vendors.Endpoints;

[Route("api/v2/vendors")]
[ApiController]
[Authorize]
public class VendorsV2Controller(
    VendorV2ListQueryHandler listQueryHandler,
    VendorSearchV2QueryHandler searchQueryHandler
) : ControllerBase
{
    private readonly VendorV2ListQueryHandler _listQueryHandler = listQueryHandler;
    private readonly VendorSearchV2QueryHandler _searchQueryHandler = searchQueryHandler;

    [HttpGet]
    [Authorize(Policy = Admin)]
    [ProducesResponseType(typeof(Page<VendorV2ListView>), 200)]
    public async Task<VsApiResult<Page<VendorV2ListView>>> GetVendors([FromQuery] VendorV2ListQuery query)
    {
        return await _listQueryHandler.Execute(query);
    }

    [HttpGet("/api/v2/public/vendors")]
    [AllowAnonymous]
    [ProducesResponseType(typeof(Page<VendorSearchV2View>), 200)]
    public async Task<VsApiResult<Page<VendorSearchV2View>>> GetVendorSearch(
        [FromQuery] VendorSearchV2Query query)
    {
        return await _searchQueryHandler.Execute(query);
    }
}
